"""Transcript replica reads: windows and change sets from stored chunks (control-plane spec transcript-replica.md).

The chunk index is a real catalog store; the chunk objects are real zstd
objects in a temporary root, wrapped to record which ones a read opens. The
last tests run the routes end to end on a real catalogd, where the first read
of a session materializes it through today's projection.
"""

from __future__ import annotations

import asyncio
import json
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from uuid import UUID
from uuid import uuid4

import pytest
from fastapi import HTTPException

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.routers.timeline as timeline_mod  # noqa: E402
import zerg.services.session_pubsub as session_pubsub  # noqa: E402
from tests_lite.live_catalog_harness import live_catalog  # noqa: F401,E402
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: F401,E402
from tests_lite.test_materialized_transcript import StoreCatalog as MaterializerCatalog  # noqa: E402
from zerg.auth.media_url_tokens import parse_media_url_token  # noqa: E402
from zerg.catalogd.models import StorageSession  # noqa: E402
from zerg.catalogd.schema import create_catalog_engine  # noqa: E402
from zerg.catalogd.schema import initialize_catalog_schema  # noqa: E402
from zerg.catalogd.store import CatalogStore  # noqa: E402
from zerg.services import transcript_reads  # noqa: E402
from zerg.services.materialized_transcript import ChunkObjects  # noqa: E402
from zerg.services.materialized_transcript import materialize_session  # noqa: E402
from zerg.services.materialized_transcript import read_stored_rows  # noqa: E402
from zerg.services.session_input_links import input_attachment_token_subject  # noqa: E402
from zerg.services.session_pubsub import SessionPubsub  # noqa: E402
from zerg.services.session_pubsub import topic_session  # noqa: E402
from zerg.services.transcript_reads import TranscriptNotReady  # noqa: E402
from zerg.services.transcript_reads import decode_place  # noqa: E402
from zerg.services.transcript_reads import encode_place  # noqa: E402
from zerg.services.transcript_reads import read_changes  # noqa: E402
from zerg.services.transcript_reads import read_window  # noqa: E402
from zerg.storage_v2.contracts import decode_render_detail_cursor_token  # noqa: E402
from zerg.storage_v2.materialized_transcript import ServedRow  # noqa: E402
from zerg.storage_v2.materialized_transcript import StoredRow  # noqa: E402
from zerg.storage_v2.materialized_transcript import Suffix  # noqa: E402
from zerg.storage_v2.materialized_transcript import encode_order  # noqa: E402
from zerg.storage_v2.materialized_transcript import rechunk  # noqa: E402

OWNER = 42
EPOCH = "018f0c3a-7b2d-7f10-8a11-000000000001"
T0 = 1_765_400_000_000_000
SHA = "ab" * 32


# ---------------------------------------------------------------- a real chunk index, counted objects


class StoreCatalog(MaterializerCatalog):
    """The materializer's chunk RPCs and the window read, answered by a real CatalogStore."""

    async def call(self, method: str, params: dict[str, Any], **kwargs) -> dict[str, Any]:
        if method != "storage.session.transcript_chunks.window.v2":
            return await super().call(method, params, **kwargs)
        self.calls.append(method)
        return self.store.window_transcript_chunks(
            session_id=params["session_id"],
            before=tuple(params["before"]) if params["before"] is not None else None,
            min_rows=params["min_rows"],
            since=params["since"],
            max_chunks=params["max_chunks"],
        )


class CountedObjects(ChunkObjects):
    """Chunk objects that remember which chunks (by first row id) a read opened."""

    def __init__(self, root: Path) -> None:
        super().__init__(root)
        self.opened: list[str] = []

    def get(self, session_id, chunk):
        self.opened.append(str(chunk["first_row_id"]))
        return super().get(session_id, chunk)


@pytest.fixture
def catalog(tmp_path: Path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    yield engine
    engine.dispose()


def _seed_session(engine, session_id: UUID, *, owner_id: int = OWNER) -> str:
    now = datetime.now(UTC)
    generation = str(uuid4())
    with engine.begin() as connection:
        connection.execute(
            StorageSession.__table__.insert().values(
                session_id=str(session_id),
                tenant_id="default",
                owner_id=str(owner_id),
                provider="codex",
                environment="local",
                machine_id="cinder",
                started_at=now - timedelta(hours=1),
                last_activity_at=now,
                transcript_revision=1,
                current_render_generation=generation,
                raw_state="durable",
                render_state="ready",
                media_state="complete",
                origin_kind="shadow",
                hidden_from_default_timeline=0,
                commit_seq=1,
                created_at=now,
                updated_at=now,
            )
        )
    return generation


def _key(index: int) -> tuple:
    return (T0 + index * 1_000, "cinder", "codex", "s.jsonl", EPOCH, index, 0)


def _row(index: int, text: str | None = None, **event: Any) -> StoredRow:
    body = {
        "kind": "event",
        "timestamp": "2026-12-11T00:00:00+00:00",
        "event": {"id": f"r{index:04d}", "cursor": None, "role": "assistant", "content_text": text or f"row {index}", **event},
    }
    return StoredRow(
        id=f"r{index:04d}",
        order=encode_order(_key(index)),
        version=None,
        hidden=False,
        hash=text or f"h{index}",
        ident=("e", f"e{index}", *_key(index)),
        body=body,
    )


async def _write(store: CatalogStore, objects: ChunkObjects, session_id: UUID, changed: list[StoredRow]) -> int:
    """Store ``changed`` as one write, the way the materializer folds rows into chunks."""
    index = store.read_transcript_chunks(session_id=str(session_id))
    chunks = [objects.get(str(session_id), chunk) for chunk in index["chunks"]]
    plan = rechunk(chunks, sorted(changed, key=lambda row: row.place))
    written = [objects.put(str(session_id), rows)[0] for rows in plan.write]
    result = store.write_transcript_chunks(
        session_id=str(session_id),
        base_revision=int(index["revision"]),
        delete_chunk_ids=tuple(chunk.chunk_id for chunk in plan.delete if chunk.chunk_id is not None),
        chunks=tuple(written),
    )
    assert result["conflict"] is False
    return int(result["revision"])


@pytest.fixture
def stored(catalog, tmp_path):
    """200 rows in four chunks (64, 64, 64, 8), one write."""
    session_id = uuid4()
    generation = _seed_session(catalog, session_id)
    store = CatalogStore(catalog)
    objects = CountedObjects(tmp_path / "objects")
    revision = asyncio.run(_write(store, objects, session_id, [_row(i) for i in range(200)]))
    objects.opened.clear()
    return {
        "session_id": session_id,
        "store": store,
        "catalogd": StoreCatalog(store),
        "objects": objects,
        "revision": revision,
        "generation": generation,
    }


def _never_materialize(*_args, **_kwargs):
    raise AssertionError("a session with chunks is never materialized by a read")


def _window(stored, **kwargs):
    return asyncio.run(
        read_window(
            stored["session_id"],
            owner_id=OWNER,
            catalogd=stored["catalogd"],
            objects=stored["objects"],
            materialize=_never_materialize,
            **kwargs,
        )
    )


def _ids(read: dict[str, Any]) -> list[str]:
    return [row["id"] for row in read["rows"]]


# ---------------------------------------------------------------- places


def test_places_round_trip_and_are_url_safe():
    for row_id in ("r0001", "src-ab12:call_9/x", "fact:api_error:hook:2026-12-11T00:00:00Z", "pos-3.0:ünïcode ✓"):
        order = encode_order(_key(7))
        place = encode_place(order, row_id)
        assert decode_place(place) == (order, row_id)
        assert all(ch.isalnum() or ch in "-_.~" for ch in place)
    for bad in ("", "abc", "ABC~cjE", "0a.0b~", "0a~***"):
        with pytest.raises(ValueError):
            decode_place(bad)


# ---------------------------------------------------------------- (i) windows


def test_tail_and_older_reads_return_the_stored_rows_touching_only_the_chunks_they_need(stored):
    objects = stored["objects"]

    tail = _window(stored, limit=50)
    assert _ids(tail) == [f"r{i:04d}" for i in range(150, 200)]
    assert tail["has_older"] is True and tail["revision"] == stored["revision"]
    # The head chunk (8 rows) and the one before it (64): never the two oldest.
    assert sorted(objects.opened) == ["r0128", "r0192"]

    objects.opened.clear()
    first = tail["rows"][0]
    older = _window(stored, limit=50, before=decode_place(encode_place(first["order"], first["id"])))
    assert _ids(older) == [f"r{i:04d}" for i in range(100, 150)]
    assert older["has_older"] is True
    # The chunk holding the place itself, whose newer rows are cut, and one more.
    assert sorted(objects.opened) == ["r0064", "r0128"]

    objects.opened.clear()
    oldest = _window(stored, limit=100, before=(older["rows"][0]["order"], older["rows"][0]["id"]))
    assert _ids(oldest) == [f"r{i:04d}" for i in range(100)]
    assert oldest["has_older"] is False
    assert sorted(objects.opened) == ["r0000", "r0064"]

    # Exactly the first chunk's rows: no older rows, so has_older is false.
    exact = _window(stored, limit=64, before=(encode_order(_key(64)), "r0064"))
    assert _ids(exact) == [f"r{i:04d}" for i in range(64)] and exact["has_older"] is False
    whole = _window(stored, limit=1000)
    assert whole["has_older"] is False and len(whole["rows"]) == 200


def test_paging_from_the_tail_reads_every_stored_row_once_in_order(stored):
    rows: list[dict[str, Any]] = []
    read = _window(stored, limit=37)
    rows[:0] = read["rows"]
    while read["has_older"]:
        read = _window(stored, limit=37, before=(rows[0]["order"], rows[0]["id"]))
        rows[:0] = read["rows"]
    revision, expected = asyncio.run(read_stored_rows(stored["session_id"], catalogd=stored["catalogd"], objects=stored["objects"]))
    assert [(row["id"], row["order"], row["version"]) for row in rows] == [(row.id, row.order, row.version) for row in expected]
    assert [row["body"]["event"]["content_text"] for row in rows] == [row.body["event"]["content_text"] for row in expected]


def test_a_read_mints_the_cursor_and_never_changes_the_stored_body(stored):
    row = _window(stored, limit=1)["rows"][0]
    cursor = decode_render_detail_cursor_token(row["body"]["event"]["cursor"])
    assert (str(cursor.render_generation), cursor.source_position) == (stored["generation"], 199)
    _revision, rows = asyncio.run(read_stored_rows(stored["session_id"], catalogd=stored["catalogd"], objects=stored["objects"]))
    assert rows[-1].body["event"]["cursor"] is None


def test_another_owner_or_an_unknown_session_is_not_served(stored):
    assert (
        asyncio.run(read_window(stored["session_id"], owner_id=7, limit=5, catalogd=stored["catalogd"], objects=stored["objects"])) is None
    )
    assert asyncio.run(read_window(uuid4(), owner_id=OWNER, limit=5, catalogd=stored["catalogd"], objects=stored["objects"])) is None
    assert (
        asyncio.run(read_changes(stored["session_id"], owner_id=7, since=0, catalogd=stored["catalogd"], objects=stored["objects"])) is None
    )


# ---------------------------------------------------------------- (ii) changes


def _changes(stored, since: int, **kwargs):
    return asyncio.run(
        read_changes(
            stored["session_id"],
            owner_id=OWNER,
            since=since,
            catalogd=stored["catalogd"],
            objects=stored["objects"],
            materialize=_never_materialize,
            **kwargs,
        )
    )


def test_changes_since_a_revision_are_exactly_the_newer_row_versions(stored):
    first = stored["revision"]
    second = asyncio.run(
        _write(
            stored["store"],
            stored["objects"],
            stored["session_id"],
            [_row(10, "edited"), _row(195, "edited"), *(_row(i) for i in range(200, 206))],
        )
    )
    stored["objects"].opened.clear()

    change = _changes(stored, first)
    assert (change["base_revision"], change["revision"], change["reset"]) == (first, second, False)
    assert _ids(change) == ["r0010", *(f"r{i:04d}" for i in range(195, 196)), *(f"r{i:04d}" for i in range(200, 206))]
    assert {row["version"] for row in change["rows"]} == {second}
    # Only chunks the second write stored are opened: the first and the head.
    assert sorted(stored["objects"].opened) == ["r0000", "r0192"]

    everything = _changes(stored, 0)
    assert everything["reset"] is False and len(everything["rows"]) == 206
    assert everything["rows"] == sorted(everything["rows"], key=lambda row: (row["order"], row["id"]))

    caught_up = _changes(stored, second)
    assert (caught_up["rows"], caught_up["revision"], caught_up["reset"]) == ([], second, False)

    # Every changed row is the row a fresh read serves.
    fresh = {row["id"]: row for row in _window(stored, limit=1000)["rows"]}
    assert all(fresh[row["id"]] == row for row in change["rows"])


def test_changes_past_a_page_or_from_another_history_answer_reset(stored, monkeypatch):
    first = stored["revision"]
    asyncio.run(_write(stored["store"], stored["objects"], stored["session_id"], [_row(i, "edited") for i in range(0, 200, 10)]))

    monkeypatch.setattr(transcript_reads, "CHANGES_MAX_ROWS", 19)
    reset = _changes(stored, first)
    assert reset["reset"] is True and reset["rows"] == [] and reset["base_revision"] == first
    monkeypatch.setattr(transcript_reads, "CHANGES_MAX_ROWS", 20)
    assert _changes(stored, first)["reset"] is False

    monkeypatch.setattr(transcript_reads, "CHANGES_MAX_BYTES", 1_000)
    assert _changes(stored, first)["reset"] is True
    monkeypatch.setattr(transcript_reads, "CHANGES_MAX_BYTES", 512 * 1024)

    # Over the chunk bound, answered from the index without opening a chunk.
    monkeypatch.setattr(transcript_reads, "CHANGES_MAX_CHUNKS", 2)
    stored["objects"].opened.clear()
    assert _changes(stored, first)["reset"] is True
    assert stored["objects"].opened == []
    monkeypatch.setattr(transcript_reads, "CHANGES_MAX_CHUNKS", 64)

    assert _changes(stored, 10**9)["reset"] is True


# ---------------------------------------------------------------- (iii) the first read materializes


class FakeProjection:
    """A session's served rows as today's projection would return them."""

    def __init__(self, count: int, *, delay: float = 0.0, fail: bool = False) -> None:
        self.count, self.delay, self.fail, self.runs = count, delay, fail, 0

    async def project(self, *, session_id, owner_id, boundary_key):
        self.runs += 1
        if self.delay:
            await asyncio.sleep(self.delay)
        if self.fail:
            raise RuntimeError("projection failed")
        rows = []
        for index in range(self.count):
            key = _key(index)
            item = {
                "kind": "event",
                "timestamp": "2026-12-11T00:00:00+00:00",
                "event": {"id": f"e{index}", "cursor": f"c{index}", "role": "assistant", "content_text": f"row {index}"},
            }
            rows.append(ServedRow(item=item, key=key, engine_id=f"e{index}"))
        return Suffix(start=None, rows=rows)


def _materializer(projection: FakeProjection):
    async def run(session_id, **kwargs):
        return await materialize_session(session_id, project=projection.project, **kwargs)

    return run


def test_a_session_with_no_chunks_is_materialized_on_first_read_and_never_served_empty(catalog, tmp_path):
    session_id = uuid4()
    _seed_session(catalog, session_id)
    catalogd, objects = StoreCatalog(CatalogStore(catalog)), CountedObjects(tmp_path / "objects")
    projection = FakeProjection(90)

    read = asyncio.run(
        read_window(session_id, owner_id=OWNER, limit=50, catalogd=catalogd, objects=objects, materialize=_materializer(projection))
    )
    assert projection.runs == 1
    assert [row["body"]["event"]["content_text"] for row in read["rows"]] == [f"row {i}" for i in range(40, 90)]
    assert read["has_older"] is True and read["revision"] > 0

    # Stored now: the next read and a changes read do not project again.
    again = asyncio.run(
        read_changes(session_id, owner_id=OWNER, since=0, catalogd=catalogd, objects=objects, materialize=_never_materialize)
    )
    assert len(again["rows"]) == 90 and projection.runs == 1


def test_a_slow_first_materialization_answers_503_and_keeps_running(catalog, tmp_path):
    session_id = uuid4()
    _seed_session(catalog, session_id)
    catalogd, objects = StoreCatalog(CatalogStore(catalog)), CountedObjects(tmp_path / "objects")
    projection = FakeProjection(5, delay=0.3)

    async def run():
        materialize = _materializer(projection)
        with pytest.raises(TranscriptNotReady):
            await read_window(
                session_id, owner_id=OWNER, limit=10, catalogd=catalogd, objects=objects, materialize=materialize, timeout=0.05
            )
        # A second reader joins the same run rather than starting another.
        with pytest.raises(HTTPException) as excinfo:
            await transcript_reads.answer(
                read_window(
                    session_id, owner_id=OWNER, limit=10, catalogd=catalogd, objects=objects, materialize=materialize, timeout=0.05
                ),
                session_id,
            )
        assert excinfo.value.status_code == 503 and excinfo.value.headers["Retry-After"] == "5"
        await asyncio.sleep(0.5)
        return await read_window(session_id, owner_id=OWNER, limit=10, catalogd=catalogd, objects=objects, materialize=_never_materialize)

    read = asyncio.run(run())
    assert projection.runs == 1
    assert len(read["rows"]) == 5 and read["has_older"] is False


def test_a_failed_first_materialization_is_never_read_as_empty(catalog, tmp_path):
    session_id = uuid4()
    _seed_session(catalog, session_id)
    catalogd, objects = StoreCatalog(CatalogStore(catalog)), CountedObjects(tmp_path / "objects")
    with pytest.raises(TranscriptNotReady):
        asyncio.run(
            read_changes(
                session_id,
                owner_id=OWNER,
                since=0,
                catalogd=catalogd,
                objects=objects,
                materialize=_materializer(FakeProjection(3, fail=True)),
            )
        )


def test_a_session_the_projection_serves_no_rows_for_reads_empty(catalog, tmp_path):
    session_id = uuid4()
    _seed_session(catalog, session_id)
    catalogd, objects = StoreCatalog(CatalogStore(catalog)), CountedObjects(tmp_path / "objects")
    read = asyncio.run(
        read_window(session_id, owner_id=OWNER, limit=10, catalogd=catalogd, objects=objects, materialize=_materializer(FakeProjection(0)))
    )
    assert read == {"revision": 0, "rows": [], "has_older": False}


# ---------------------------------------------------------------- (v) what a read mints


def test_media_and_attachment_urls_are_signed_at_read_time_and_lite_cuts_tool_bodies(catalog, tmp_path):
    session_id = uuid4()
    _seed_session(catalog, session_id)
    store, objects = CatalogStore(catalog), CountedObjects(tmp_path / "objects")
    long_output = "\n".join(f"line {i}" for i in range(200))
    rows = [
        _row(
            0,
            media_refs=[{"sha256": SHA, "blob_url": f"/api/media/{SHA}/blob", "thumb_url": f"/api/media/{SHA}/blob"}],
            input_origin={
                "attachments": [{"filename": "a.png", "url": f"/api/sessions/{session_id}/input-attachments/req-1/0"}],
                "attachment_urls": [f"/api/sessions/{session_id}/input-attachments/req-1/0"],
            },
        ),
        _row(1, tool_name="exec_command", tool_input_json={"cmd": "x" * 1_000}, tool_output_text=long_output),
    ]
    asyncio.run(_write(store, objects, session_id, rows))
    catalogd = StoreCatalog(store)

    full = asyncio.run(
        read_window(session_id, owner_id=OWNER, limit=10, catalogd=catalogd, objects=objects, materialize=_never_materialize)
    )
    media = full["rows"][0]["body"]["event"]["media_refs"][0]
    for url in (media["blob_url"], media["thumb_url"]):
        path, _, query = url.partition("?mt=")
        assert path == f"/api/media/{SHA}/blob" and parse_media_url_token(query, sha256=SHA) == OWNER
    origin = full["rows"][0]["body"]["event"]["input_origin"]
    subject = input_attachment_token_subject(session_id, "req-1", 0)
    for url in (origin["attachments"][0]["url"], origin["attachment_urls"][0]):
        path, _, query = url.partition("?mt=")
        assert path == f"/api/sessions/{session_id}/input-attachments/req-1/0"
        assert parse_media_url_token(query, sha256=subject) == OWNER
    # Each reader gets its own credential; the stored body has none.
    other = asyncio.run(read_window(session_id, owner_id=OWNER + 1, limit=10, catalogd=catalogd, objects=objects))
    assert other is None
    _revision, held = asyncio.run(read_stored_rows(session_id, catalogd=catalogd, objects=objects))
    assert held[0].body["event"]["media_refs"][0]["blob_url"] == f"/api/media/{SHA}/blob"

    tool = full["rows"][1]["body"]["event"]
    assert tool["tool_output_text"] == long_output and "tool_output_truncated" not in tool
    lite = asyncio.run(
        read_window(session_id, owner_id=OWNER, limit=10, detail="lite", catalogd=catalogd, objects=objects, materialize=_never_materialize)
    )
    cut = lite["rows"][1]["body"]["event"]
    assert len(cut["tool_output_text"]) < len(long_output) and cut["tool_output_truncated"] is True
    assert cut["tool_output_original_chars"] == len(long_output)
    assert len(cut["tool_input_json"]["cmd"]) == 300 and cut["tool_input_truncated"] is True
    assert lite["rows"][0]["body"]["event"]["media_refs"][0]["blob_url"].startswith(f"/api/media/{SHA}/blob?mt=")


# ---------------------------------------------------------------- (iv) the workspace stream


class _Request:
    def __init__(self) -> None:
        self.disconnected = False

    async def is_disconnected(self) -> bool:
        return self.disconnected


async def _frames_until(stream, count: int) -> list[dict]:
    return [await asyncio.wait_for(anext(stream), timeout=5.0) for _ in range(count)]


@pytest.mark.parametrize("opted_in", [False, True])
def test_the_stream_forwards_change_sets_only_to_a_connection_that_asked(opted_in):
    bus = SessionPubsub()
    session_id = uuid4()
    topic = topic_session(str(session_id))
    change = {
        "kind": "transcript_changes",
        "session_id": str(session_id),
        "base_revision": 7,
        "revision": 9,
        "rows": [
            {
                "id": "r1",
                "order": "0a",
                "version": 9,
                "body": {"event": {"id": "r1", "media_refs": [{"blob_url": f"/api/media/{SHA}/blob"}]}},
            }
        ],
        "reset": False,
    }

    async def run():
        request = _Request()
        stream = timeline_mod._live_catalog_workspace_stream(
            request,
            session_id=session_id,
            skip_initial=True,
            last_event_id=None,
            stream_epoch=bus.stream_epoch,
            owner_id=OWNER,
            transcript_changes=opted_in,
            materialized_revision=7 if opted_in else None,
        )
        try:
            opening = await _frames_until(stream, 3)
            bus.publish(topic, change)
            bus.publish(topic, {"kind": "runtime", "session_id": str(session_id)})
            return opening, await _frames_until(stream, 2 if opted_in else 1)
        finally:
            request.disconnected = True
            await stream.aclose()

    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(session_pubsub, "_bus", bus)

        async def no_lookup(*_args):
            return None, None

        patch.setattr(timeline_mod, "_workspace_commit_lookup", no_lookup)
        opening, frames = asyncio.run(run())

    connected = json.loads(opening[0]["data"])
    assert [frame["event"] for frame in opening] == ["connected", "host_lifecycle", "workspace_changed"]
    if opted_in:
        assert connected["materialized_revision"] == 7
        assert [frame["event"] for frame in frames] == ["transcript_changes", "workspace_changed"]
        assert frames[0]["id"] == "1"
        data = json.loads(frames[0]["data"])
        url = data["rows"][0]["body"]["event"]["media_refs"][0].pop("blob_url")
        # Signed for this reader; the published rows themselves stay unsigned.
        assert parse_media_url_token(url.partition("?mt=")[2], sha256=SHA) == OWNER
        assert change["rows"][0]["body"]["event"]["media_refs"][0]["blob_url"] == f"/api/media/{SHA}/blob"
        expected = json.loads(json.dumps({key: value for key, value in change.items() if key != "kind"}))
        expected["rows"][0]["body"]["event"]["media_refs"][0].pop("blob_url")
        assert data == expected
    else:
        assert "materialized_revision" not in connected
        # The change set is not even a wake to a connection that did not ask.
        assert [frame["event"] for frame in frames] == ["workspace_changed"]
    assert json.loads(frames[-1]["data"])["change_kind"] == "runtime" and frames[-1]["id"] == "2"


# ---------------------------------------------------------------- the routes, end to end


def _seed_live(live, *, objects: int = 60):
    owner_id = live.create_user("replica-reads@example.test")
    token = live.create_device_token(owner_id=owner_id, device_id="cinder")
    session_id, generation_id = uuid4(), uuid4()
    base = datetime(2026, 11, 1, tzinfo=UTC)
    for index in range(objects):
        live.commit_session(
            owner_id=owner_id,
            session_id=session_id,
            generation_id=generation_id,
            texts=(f"question {index}", f"answer {index}"),
            now=base + timedelta(seconds=index),
        )
    return owner_id, token, session_id


def test_the_routes_serve_the_whole_projection_as_stored_rows(live_catalog, live_catalog_client):  # noqa: F811
    owner_id, token, session_id = _seed_live(live_catalog)
    headers = {"X-Agents-Token": token}
    base = f"/agents/sessions/{session_id}"

    projection = live_catalog_client.get(
        f"{base}/projection", params={"anchor": "start", "limit": 1000, "branch_mode": "all"}, headers=headers
    )
    assert projection.status_code == 200, projection.text
    expected = [item["event"]["content_text"] for item in projection.json()["items"] if item.get("event")]
    assert len(expected) == 120

    # First read: nothing stored yet, so the read materializes the session.
    tail = live_catalog_client.get(f"{base}/transcript", params={"limit": 50}, headers=headers)
    assert tail.status_code == 200, tail.text
    body = tail.json()
    assert body["has_older"] is True and len(body["rows"]) == 50
    rows = body["rows"]
    while body["has_older"]:
        first = rows[0]
        body = live_catalog_client.get(
            f"{base}/transcript", params={"limit": 50, "before": encode_place(first["order"], first["id"])}, headers=headers
        ).json()
        rows = body["rows"] + rows
    assert [row["body"]["event"]["content_text"] for row in rows] == expected

    changes = live_catalog_client.get(f"{base}/transcript/changes", params={"since": 0}, headers=headers).json()
    assert changes["reset"] is False and changes["base_revision"] == 0
    assert [row["id"] for row in changes["rows"]] == [row["id"] for row in rows]
    assert (
        live_catalog_client.get(f"{base}/transcript/changes", params={"since": changes["revision"]}, headers=headers).json()["rows"] == []
    )

    # The browser route reads the same rows under a session cookie.
    cookie = live_catalog.browser_cookie(owner_id=owner_id, email="replica-reads@example.test")
    browser = live_catalog_client.get(
        f"/timeline/sessions/{session_id}/transcript", params={"limit": 5, "detail": "lite"}, cookies={"longhouse_session": cookie}
    )
    assert browser.status_code == 200, browser.text
    assert [row["id"] for row in browser.json()["rows"]] == [row["id"] for row in rows[-5:]]

    assert live_catalog_client.get(f"{base}/transcript", params={"before": "not-a-place"}, headers=headers).status_code == 400
    assert live_catalog_client.get(f"/agents/sessions/{uuid4()}/transcript", headers=headers).status_code == 404


def _census():
    import importlib.util

    path = Path(__file__).resolve().parents[2] / "scripts" / "ops" / "transcript-window-census.py"
    spec = importlib.util.spec_from_file_location("transcript_window_census", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_the_materialized_census_agrees_on_a_fresh_session_and_sees_a_dropped_row(live_catalog, live_catalog_client):  # noqa: F811
    _owner_id, token, session_id = _seed_live(live_catalog, objects=30)
    census = _census()

    class ClientHost(census.Host):
        def __init__(self, drop: str | None = None) -> None:
            self.drop = drop

        def get(self, path: str, **params: object) -> dict:
            response = live_catalog_client.get(
                f"/agents/sessions/{path}", params={k: v for k, v in params.items() if v is not None}, headers={"X-Agents-Token": token}
            )
            assert response.status_code == 200, response.text
            body = response.json()
            if self.drop and "/transcript" in path:
                body["rows"] = [row for row in body["rows"] if row["body"]["event"].get("content_text") != self.drop]
            return body

    examples: list = []
    totals = census.materialized_census(ClientHost(), [str(session_id)], 25, examples)
    assert totals["sessions"] == 1 and totals["pages"] == 3 and totals["rows"] == 60, totals
    for name in (
        "missing",
        "extra",
        "diff_rows",
        "out_of_order",
        "duplicate_ids",
        "changes_reset",
        "changes_disagree_with_pages",
        "changes_missing_rows",
    ):
        assert totals[name] == 0, (name, totals, examples)

    dropped = census.materialized_census(ClientHost(drop="answer 3"), [str(session_id)], 25, [])
    assert dropped["missing"] == 1 and dropped["sessions_diverged"] == 1
