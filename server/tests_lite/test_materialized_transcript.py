"""Materialized transcript: stored rows, frozen ids, change sets (control-plane spec transcript-replica.md).

The projection is faked here as a pure function of a session's state, so
these tests prove the materializer, not the projection: that a session stored
in one pass and stored incrementally (appends, an in-place tool completion, a
hidden row, a moved row, a synthesized row placed before the suffix) end with
the same rows, and that the change sets the writes return, applied in order by
the client's rule (a port of web/src/shared/transcript/replica.ts), rebuild
exactly the stored rows. The chunk index is a real catalog.
"""

from __future__ import annotations

import asyncio
import itertools
import random
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from uuid import UUID
from uuid import uuid4

import pytest

from zerg.catalogd.models import StorageSession
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.services.materialized_transcript import ChunkObjects
from zerg.services.materialized_transcript import MaterializeConflict
from zerg.services.materialized_transcript import key_before
from zerg.services.materialized_transcript import materialize_session
from zerg.services.materialized_transcript import read_stored_rows
from zerg.storage_v2.materialized_transcript import CHUNK_ROWS
from zerg.storage_v2.materialized_transcript import Chunk
from zerg.storage_v2.materialized_transcript import ServedRow
from zerg.storage_v2.materialized_transcript import StoredRow
from zerg.storage_v2.materialized_transcript import Suffix
from zerg.storage_v2.materialized_transcript import assign_ids
from zerg.storage_v2.materialized_transcript import encode_order
from zerg.storage_v2.materialized_transcript import plan_changes
from zerg.storage_v2.materialized_transcript import rechunk
from zerg.storage_v2.materialized_transcript import stored_body
from zerg.storage_v2.materialized_transcript import synthesized_order
from zerg.storage_v2.materialized_transcript import turn_boundary
from zerg.storage_v2.row_identity import source_tag

EPOCH = "018f0c3a-7b2d-7f10-8a11-000000000001"
T0 = 1_765_400_000_000_000


# ---------------------------------------------------------------- a fake projection


def _key(pos: int, *, time_us: int | None = None, machine: str = "cinder", source: str = "s.jsonl") -> tuple:
    return (time_us if time_us is not None else T0 + pos * 1_000, machine, "codex", source, EPOCH, pos, 0)


def _iso(time_us: int) -> str:
    return datetime.fromtimestamp(time_us / 1_000_000, tz=UTC).isoformat()


def _event_item(session_id: UUID, row_id: str, key: tuple, role: str, text: str, **extra: Any) -> dict[str, Any]:
    return {
        "kind": "event",
        "session_id": str(session_id),
        "timestamp": _iso(key[0]),
        "event": {
            "id": row_id,
            "cursor": f"cursor-{row_id}-{random.random()}",
            "role": role,
            "content_text": text,
            "interaction_kind": None,
            "tool_call_state": extra.get("tool_call_state"),
            "media_refs": extra.get("media_refs", []),
            "timestamp": _iso(key[0]),
        },
    }


def _synth_item(session_id: UUID, row_id: str, time_us: int, text: str) -> dict[str, Any]:
    return {
        "kind": "event",
        "session_id": str(session_id),
        "timestamp": _iso(time_us),
        "event": {"id": row_id, "cursor": None, "role": "system", "content_text": text, "interaction_kind": "provider_notification"},
    }


class FakeSession:
    """A session's served rows as today's projection would return them, at each point in its history."""

    def __init__(self, session_id: UUID) -> None:
        self.session_id = session_id
        # engine id -> (key, role, text, extra)
        self.events: dict[str, tuple[tuple, str, str, dict[str, Any]]] = {}
        # projected id -> (time, text, session_scoped)
        self.synthesized: dict[str, tuple[int, str, bool]] = {}
        self.projections: list[tuple | None] = []

    def event(self, engine_id: str, key: tuple, role: str, text: str, **extra: Any) -> None:
        self.events[engine_id] = (key, role, text, extra)

    def rows(self) -> list[tuple[tuple, ServedRow]]:
        rows = []
        for engine_id, (key, role, text, extra) in self.events.items():
            served_id = engine_id if key[3] == "s.jsonl" else f"src-{source_tag(key[1], key[3])}:{engine_id}"
            rows.append(
                (key, ServedRow(item=_event_item(self.session_id, served_id, key, role, text, **extra), key=key, engine_id=engine_id))
            )
        for row_id, (time_us, text, _scoped) in self.synthesized.items():
            rows.append(((time_us, "~"), ServedRow(item=_synth_item(self.session_id, row_id, time_us, text))))
        rows.sort(key=lambda pair: (pair[0][0], pair[0][1:] if pair[1].key is not None else ("￿",)))
        return rows

    async def project(self, *, session_id: UUID, owner_id: int, boundary_key) -> Suffix:
        """Rows at or after the boundary, synthesized rows at or after its time, and every session-scoped one."""
        assert session_id == self.session_id and owner_id == 42
        self.projections.append(tuple(boundary_key) if boundary_key is not None else None)
        out = []
        for key, row in self.rows():
            if boundary_key is None:
                out.append(row)
            elif row.key is not None:
                if row.key >= tuple(boundary_key):
                    out.append(row)
            elif key[0] >= boundary_key[0] or self.synthesized[row.projected_id][2]:
                out.append(row)
        return Suffix(start=encode_order(boundary_key) if boundary_key is not None else None, rows=out)


# ---------------------------------------------------------------- the client's rule, ported


def _window_key(row: dict[str, Any]) -> str:
    return f"{row['order']}\u0000{row['id']}"


def apply_change_set(replica: dict[str, Any], change: dict[str, Any]) -> str:
    """replica.ts applyChangeSet: a straight port, for a replica whose window is the whole log or starts at ``from``."""
    if change.get("reset"):
        return "reset"
    if change["revision"] <= replica["revision"]:
        return "stale"
    if change["base_revision"] != replica["revision"]:
        return "gap"
    by_id = dict(replica["rows"])
    for row in change["rows"]:
        held = by_id.get(row["id"])
        if held is not None and held["version"] >= row["version"]:
            continue
        if replica["from"] is None or _window_key(row) >= replica["from"]:
            by_id[row["id"]] = row
        else:
            by_id.pop(row["id"], None)
    if not by_id and replica["from"] is not None:
        return "reset"
    replica["rows"] = by_id
    replica["revision"] = change["revision"]
    return "applied"


def _as_wire(row: StoredRow) -> dict[str, Any]:
    return row.wire(version=int(row.version or 0))


# ---------------------------------------------------------------- a real chunk index


class StoreCatalog:
    """The two chunk RPCs answered by a real CatalogStore (the RPC framing has its own test)."""

    def __init__(self, store: CatalogStore) -> None:
        self.store = store
        self.calls: list[str] = []
        self.before_write = None

    async def call(self, method: str, params: dict[str, Any], **_kwargs) -> dict[str, Any]:
        self.calls.append(method)
        if method == "storage.session.transcript_chunks.read.v2":
            return self.store.read_transcript_chunks(session_id=params["session_id"])
        if method == "storage.session.transcript_chunks.select.v2":
            return self.store.select_transcript_chunks(
                session_id=params["session_id"],
                since=tuple(params["since"]) if params.get("since") is not None else None,
                before=tuple(params["before"]) if params.get("before") is not None else None,
                before_limit=params.get("before_limit", 0),
                cover=tuple(tuple(place) for place in params.get("cover", ())),
                probes=tuple(params.get("probes", ())),
                pinned=params.get("pinned", False),
            )
        if method == "storage.session.transcript_chunks.known.batch.v2":
            return self.store.transcript_chunks_known_batch(object_hashes=tuple(params["object_hashes"]))
        if method == "storage.session.transcript_chunks.write.v2":
            if self.before_write is not None:
                hook, self.before_write = self.before_write, None
                hook()
            return self.store.write_transcript_chunks(
                session_id=params["session_id"],
                base_revision=params["base_revision"],
                delete_chunk_ids=tuple(params["delete_chunk_ids"]),
                chunks=tuple(params["chunks"]),
            )
        raise AssertionError(method)


@pytest.fixture
def catalog(tmp_path: Path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    yield engine
    engine.dispose()


def _seed_session(engine, session_id: UUID) -> None:
    now = datetime.now(UTC)
    with engine.begin() as connection:
        connection.execute(
            StorageSession.__table__.insert().values(
                session_id=str(session_id),
                tenant_id="default",
                owner_id="42",
                provider="codex",
                environment="local",
                machine_id="cinder",
                started_at=now - timedelta(hours=1),
                last_activity_at=now,
                transcript_revision=1,
                current_render_generation=str(uuid4()),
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


async def _materialize(engine, session: FakeSession, objects: ChunkObjects, from_key=None, catalogd=None):
    return await materialize_session(
        session.session_id,
        from_key,
        owner_id=42,
        catalogd=catalogd or StoreCatalog(CatalogStore(engine)),
        objects=objects,
        project=session.project,
    )


def _visible(rows: list[StoredRow]) -> list[tuple[str, str, str]]:
    return [(row.id, row.order, row.hash) for row in rows if not row.hidden]


# ---------------------------------------------------------------- order and body


def test_order_strings_sort_exactly_like_order_key_tuples():
    rng = random.Random(7)
    alphabet = ["", "a", "ab", "a-b", "b", "Z", "é", "日本", "\U0001f600", "a.b", "0", "-"]
    keys = {
        (
            rng.randint(-(1 << 40), 1 << 40) if rng.random() < 0.3 else rng.choice([T0, T0 + 1]),
            rng.choice(alphabet[1:]),
            rng.choice(["codex", "claude"]),
            rng.choice(alphabet),
            str(UUID(int=rng.choice([0, 1, 2, 1 << 100]))),
            rng.choice([0, 1, 255, 256, (1 << 64) - 1]),
            rng.choice([0, 1, (1 << 32) - 1]),
        )
        for _ in range(3_000)
    }
    by_tuple = sorted(keys)
    by_string = sorted(keys, key=encode_order)
    assert by_string == by_tuple
    # The client compares UTF-16 code units; ASCII output makes that the same order.
    assert all(encode_order(key).isascii() for key in keys)
    # A synthesized row stands after every real row of its microsecond and before the next one.
    key = _key(3)
    assert encode_order(key) < synthesized_order(key[0], "fact:api_error:3") < encode_order((key[0] + 1, "a", "codex", "", EPOCH, 0, 0))


def test_key_before_is_the_place_just_before_a_row():
    key = _key(4)
    assert key_before(key) == (key[0], "cinder", "codex", "s.jsonl", EPOCH, 3, (1 << 32) - 1)
    assert key_before((*key[:5], 4, 2)) == (*key[:5], 4, 1)
    first = key_before((*key[:5], 0, 0))
    assert first is not None and first < (*key[:5], 0, 0) and first[4] < EPOCH
    assert key_before((key[0], "m", "codex", "s", str(UUID(int=0)), 0, 0)) is None


def test_stored_body_drops_what_a_read_mints():
    session_id = uuid4()
    item = _event_item(
        session_id,
        "u1",
        _key(0),
        "user",
        "look",
        media_refs=[{"sha256": "ab", "blob_url": "/api/media/ab/blob?mt=SIGNED", "thumb_url": "/api/media/cd/blob?mt=SIGNED2"}],
    )
    item["event"]["input_origin"] = {
        "attachments": [{"url": "/api/sessions/x/inputs/y/attachments/0?mt=SIG", "mime_type": "image/png"}],
        "attachment_urls": ["/api/sessions/x/inputs/y/attachments/0?mt=SIG"],
    }
    body = stored_body(item, row_id="frozen")
    event = body["event"]
    assert event["id"] == "frozen" and event["cursor"] is None
    assert event["media_refs"][0]["blob_url"] == "/api/media/ab/blob"
    assert event["media_refs"][0]["thumb_url"] == "/api/media/cd/blob"
    assert event["input_origin"]["attachments"][0]["url"] == "/api/sessions/x/inputs/y/attachments/0"
    assert event["input_origin"]["attachment_urls"] == ["/api/sessions/x/inputs/y/attachments/0"]
    assert item["event"]["cursor"].startswith("cursor-"), "the served item is not changed"


# ---------------------------------------------------------------- frozen ids


def _stored(row: ServedRow, row_id: str, *, version: int = 1) -> StoredRow:
    body = stored_body(row.item, row_id=row_id)
    return StoredRow(id=row_id, order=encode_order(row.key), version=version, hidden=False, hash="h", ident=row.ident, body=body)


def test_ids_survive_a_primary_source_flip_and_name_new_collisions():
    session_id = uuid4()
    a_key = _key(1, source="a.jsonl")
    a = ServedRow(item=_event_item(session_id, "X", a_key, "assistant", "hi"), key=a_key, engine_id="X")
    stored = [_stored(a, "X")]
    # An older source arrives: it becomes primary, so the read now serves A's row as src-<A>:X and B's copy-free row as X.
    b_key = _key(0, source="b.jsonl", time_us=T0 - 5)
    flipped_a = ServedRow(
        item=_event_item(session_id, f"src-{source_tag('cinder', 'a.jsonl')}:X", a_key, "assistant", "hi"), key=a_key, engine_id="X"
    )
    b = ServedRow(item=_event_item(session_id, "X", b_key, "assistant", "older"), key=b_key, engine_id="X")
    ids = assign_ids([b, flipped_a], stored)
    assert ids == [f"src-{source_tag('cinder', 'b.jsonl')}:X", "X"]


def test_a_repeated_engine_id_in_one_source_keeps_the_name_it_was_stored_under():
    session_id = uuid4()
    first = ServedRow(item=_event_item(session_id, "dup", _key(5), "assistant", "one"), key=_key(5), engine_id="dup")
    stored = [_stored(first, "dup")]
    # A suffix read that starts after the first row: the read serves the repeat under the bare id.
    repeat = ServedRow(item=_event_item(session_id, "dup", _key(90), "assistant", "two"), key=_key(90), engine_id="dup")
    suffix = Suffix(start=encode_order(_key(50)), rows=[repeat])
    changed = plan_changes(stored, suffix)
    assert [(row.id, row.hidden) for row in changed] == [("pos-90.0:dup", False)]
    # A whole-session read that renames the repeat itself changes nothing about either id.
    named = ServedRow(item=_event_item(session_id, "pos-90.0:dup", _key(90), "assistant", "two"), key=_key(90), engine_id="dup")
    assert assign_ids([first, named], [*stored, changed[0]]) == ["dup", "pos-90.0:dup"]


# ---------------------------------------------------------------- chunking


def _row(index: int, *, version: int | None = 1) -> StoredRow:
    return StoredRow(
        id=f"r{index:05d}",
        order=encode_order(_key(index)),
        version=version,
        hidden=False,
        hash=str(index),
        ident=("e", f"r{index}", *_key(index)),
        body={},
    )


def test_appends_rewrite_only_the_head_chunk():
    rows = [_row(index) for index in range(200)]
    first = rechunk([], rows)
    assert [len(piece) for piece in first.write] == [64, 64, 64, 8]
    chunks = [Chunk(chunk_id=index, version=1, rows=piece) for index, piece in enumerate(first.write)]
    appended = rechunk(chunks, [_row(200, version=None), _row(201, version=None)])
    assert [chunk.chunk_id for chunk in appended.delete] == [3]
    assert [len(piece) for piece in appended.write] == [10]
    # A changed row in the middle rewrites its own chunk, and a chunk that outgrows the size splits.
    middle = rechunk(chunks, [_row(70, version=None)])
    assert [chunk.chunk_id for chunk in middle.delete] == [1] and [len(piece) for piece in middle.write] == [64]
    head_full = rechunk(chunks, [_row(index, version=None) for index in range(200, 300)])
    assert [len(piece) for piece in head_full.write] == [CHUNK_ROWS, 44]


def test_turn_boundary_backs_up_to_the_first_row_of_the_prompt():
    session_id = uuid4()
    rows = []
    for pos, (row_id, role) in enumerate([("u1", "user"), ("a1", "assistant"), ("u2", "user"), ("u2-text-1", "user"), ("a2", "assistant")]):
        served = ServedRow(item=_event_item(session_id, row_id, _key(pos), role, ""), key=_key(pos), engine_id=row_id)
        rows.append(_stored(served, row_id))
    assert turn_boundary(rows, encode_order(_key(4))).id == "u2"
    assert turn_boundary(rows, encode_order(_key(99))).id == "u2"
    assert turn_boundary(rows, encode_order(_key(1))).id == "u1"
    assert turn_boundary(rows, encode_order(_key(0, time_us=T0 - 1))) is None


# ---------------------------------------------------------------- incremental equals one pass


def _history(session: FakeSession) -> list[tuple | None]:
    """Steps of one session's history; each mutates the fake session and returns the from key a writer would enqueue."""

    def first():
        session.event("u1", _key(0), "user", "fix the build")
        session.event("a1", _key(1), "assistant", "looking")
        session.event("c1", _key(2), "assistant", "run tests", tool_call_state="running")
        return None

    def complete_and_append():
        # In place: the call completes once its result lands; then a new turn.
        session.event("c1", _key(2), "assistant", "run tests", tool_call_state="completed")
        session.event("r1", _key(3), "tool", "ok")
        session.event("a2", _key(4), "assistant", "done")
        session.event("u2", _key(5), "user", "now deploy")
        session.event("a3", _key(6), "assistant", "deploying", media_refs=[{"blob_url": "/api/media/aa/blob?mt=1"}])
        session.synthesized["fact:api_error:6"] = (_key(6)[0] + 1, "API error: overloaded", False)
        return _key(3)

    def hide_and_place_early():
        # a3 is superseded (a provisional row the read no longer serves); a send
        # receipt from the first turn failed and is placed where it failed.
        del session.events["a3"]
        session.event("a4", _key(7), "assistant", "deployed")
        session.synthesized["receipt:r-1:failure"] = (_key(1)[0] + 10, "Send failed: offline", True)
        return _key(7)

    def move_and_continue():
        # A rebuild renumbers a4 (Cursor's store render), then a new turn.
        del session.events["a4"]
        session.event("a4", _key(8, time_us=_key(7)[0]), "assistant", "deployed")
        session.event("u3", _key(9), "user", "thanks")
        session.event("a5", _key(10), "assistant", "welcome")
        return _key(8, time_us=_key(7)[0])

    def nothing_new():
        return _key(10)

    return [first, complete_and_append, hide_and_place_early, move_and_continue, nothing_new]


@pytest.mark.asyncio
async def test_incremental_materialization_equals_one_pass_and_change_sets_rebuild_it(catalog, tmp_path):
    incremental = FakeSession(uuid4())
    _seed_session(catalog, incremental.session_id)
    objects = ChunkObjects(tmp_path / "objects")
    replica: dict[str, Any] = {"revision": 0, "rows": {}, "from": None}
    revisions = []
    for step in _history(incremental):
        from_key = step()
        result = await _materialize(catalog, incremental, objects, from_key)
        assert result is not None
        outcome = apply_change_set(replica, result)
        assert outcome == ("applied" if result["rows"] else "stale")
        revisions.append(result["revision"])
    assert revisions == sorted(revisions) and revisions[-1] == revisions[-2], "the last run found nothing to change"
    # Suffixes started at turn boundaries, never at the session start after the first run.
    assert incremental.projections[0] is None and all(key is not None for key in incremental.projections[1:])
    assert incremental.projections[1] == _key(0) and incremental.projections[3] == _key(5)

    revision, stored = await read_stored_rows(incremental.session_id, catalogd=StoreCatalog(CatalogStore(catalog)), objects=objects)
    assert revision == revisions[-1]
    hidden = {row.id for row in stored if row.hidden}
    assert hidden == {"a3"}
    by_id = {row.id: row for row in stored}
    assert by_id["c1"].body["event"]["tool_call_state"] == "completed"
    assert by_id["a4"].order == encode_order(_key(8, time_us=_key(7)[0]))
    assert by_id["receipt:r-1:failure"].order < by_id["u2"].order
    assert by_id["a3"].body["event"]["media_refs"][0]["blob_url"] == "/api/media/aa/blob"

    # The client's replica, built only from change sets, is exactly the stored rows.
    assert replica["revision"] == revision
    assert sorted(replica["rows"].values(), key=_window_key) == [_as_wire(row) for row in stored]

    # The same final session, materialized in one pass.
    one_pass = FakeSession(uuid4())
    one_pass.session_id = incremental.session_id
    one_pass.events, one_pass.synthesized = incremental.events, incremental.synthesized
    fresh_catalog = create_catalog_engine(tmp_path / "fresh.db")
    initialize_catalog_schema(fresh_catalog)
    try:
        _seed_session(fresh_catalog, one_pass.session_id)
        fresh_objects = ChunkObjects(tmp_path / "fresh-objects")
        await _materialize(fresh_catalog, one_pass, fresh_objects)
        _revision, whole = await read_stored_rows(
            one_pass.session_id, catalogd=StoreCatalog(CatalogStore(fresh_catalog)), objects=fresh_objects
        )
    finally:
        fresh_catalog.dispose()
    assert _visible(whole) == _visible(stored)
    assert [(row.id, row.body) for row in whole] == [(row.id, row.body) for row in stored if not row.hidden]


@pytest.mark.asyncio
async def test_random_histories_converge_for_the_client_and_match_one_pass(catalog, tmp_path):
    """Many sessions, random appends, completions, hides and moves: stored rows equal one pass, replicas equal stored rows."""
    for seed in range(12):
        rng = random.Random(seed)
        session = FakeSession(uuid4())
        _seed_session(catalog, session.session_id)
        objects = ChunkObjects(tmp_path / f"objects-{seed}")
        replica: dict[str, Any] = {"revision": 0, "rows": {}, "from": None}
        positions = itertools.count()
        removed: set[str] = set()
        for _step in range(rng.randint(3, 9)):
            touched = []
            for _ in range(rng.randint(1, 90)):
                pos = next(positions)
                role = "user" if rng.random() < 0.15 else rng.choice(["assistant", "tool"])
                session.event(f"e{pos}", _key(pos), role, f"text {pos}", tool_call_state="running" if role == "tool" else None)
                touched.append(_key(pos))
            live = [engine_id for engine_id in session.events if engine_id not in removed]
            if live and rng.random() < 0.5:
                engine_id = rng.choice(live[-30:])
                key, role, text, extra = session.events[engine_id]
                session.event(engine_id, key, role, text, tool_call_state="completed")
                touched.append(key)
            if len(live) > 3 and rng.random() < 0.3:
                engine_id = rng.choice(live[-10:])
                touched.append(session.events.pop(engine_id)[0])
                removed.add(engine_id)
            if rng.random() < 0.3:
                at = rng.choice(touched)[0] + 1
                session.synthesized[f"fact:api_error:{at}"] = (at, "API error", False)
            from_key = min(touched) if replica["revision"] else None
            result = await _materialize(catalog, session, objects, from_key)
            assert apply_change_set(replica, result) in {"applied", "stale"}
        revision, stored = await read_stored_rows(session.session_id, catalogd=StoreCatalog(CatalogStore(catalog)), objects=objects)
        assert replica["revision"] == revision
        assert sorted(replica["rows"].values(), key=_window_key) == [_as_wire(row) for row in stored]
        whole = plan_changes([], Suffix(start=None, rows=[row for _key_, row in session.rows()]))
        assert _visible(whole) == _visible(stored), f"seed {seed}"


# ---------------------------------------------------------------- idempotence and concurrency


@pytest.mark.asyncio
async def test_running_twice_and_concurrently_writes_once(catalog, tmp_path):
    session = FakeSession(uuid4())
    _seed_session(catalog, session.session_id)
    for pos in range(5):
        session.event(f"e{pos}", _key(pos), "user" if pos == 0 else "assistant", str(pos))
    objects = ChunkObjects(tmp_path / "objects")
    catalogd = StoreCatalog(CatalogStore(catalog))
    first, second = await asyncio.gather(
        _materialize(catalog, session, objects, catalogd=catalogd), _materialize(catalog, session, objects, catalogd=catalogd)
    )
    assert len(first["rows"]) == 5 and second["rows"] == [] and second["revision"] == first["revision"]
    assert catalogd.calls.count("storage.session.transcript_chunks.write.v2") == 1
    again = await _materialize(catalog, session, objects, _key(4), catalogd=catalogd)
    assert again == {"session_id": str(session.session_id), "base_revision": first["revision"], "revision": first["revision"], "rows": []}


@pytest.mark.asyncio
async def test_a_write_from_another_process_in_between_is_refused_and_recomputed(catalog, tmp_path):
    session = FakeSession(uuid4())
    _seed_session(catalog, session.session_id)
    session.event("u1", _key(0), "user", "hi")
    objects = ChunkObjects(tmp_path / "objects")
    store = CatalogStore(catalog)
    catalogd = StoreCatalog(store)
    base = await _materialize(catalog, session, objects, catalogd=catalogd)
    session.event("a1", _key(1), "assistant", "hello")

    def other_writer():
        # Another process stores the same append first.
        index = store.read_transcript_chunks(session_id=str(session.session_id))
        stored = objects.get(str(session.session_id), index["chunks"][0]).rows
        changed = plan_changes(list(stored), Suffix(start=None, rows=[row for _key_, row in session.rows()]))
        plan = rechunk([objects.get(str(session.session_id), chunk) for chunk in index["chunks"]], changed)
        written = store.write_transcript_chunks(
            session_id=str(session.session_id),
            base_revision=index["revision"],
            delete_chunk_ids=tuple(chunk.chunk_id for chunk in plan.delete),
            chunks=tuple(objects.put(str(session.session_id), rows)[0] for rows in plan.write),
        )
        assert written["conflict"] is False

    catalogd.before_write = other_writer
    result = await _materialize(catalog, session, objects, _key(1), catalogd=catalogd)
    assert catalogd.calls.count("storage.session.transcript_chunks.write.v2") == 2
    # The refused run read the other writer's chunks and found nothing left to write.
    assert result["rows"] == [] and result["revision"] > base["revision"]

    refused = store.write_transcript_chunks(
        session_id=str(session.session_id), base_revision=base["revision"], delete_chunk_ids=(), chunks=()
    )
    assert refused == {"conflict": True, "revision": result["revision"]}


@pytest.mark.asyncio
async def test_a_session_that_never_stops_moving_raises(catalog, tmp_path):
    session = FakeSession(uuid4())
    _seed_session(catalog, session.session_id)
    session.event("u1", _key(0), "user", "hi")
    objects = ChunkObjects(tmp_path / "objects")
    store = CatalogStore(catalog)

    class Racing(StoreCatalog):
        async def call(self, method, params, **kwargs):
            if method == "storage.session.transcript_chunks.write.v2":
                return {"conflict": True, "revision": 99}
            return await super().call(method, params, **kwargs)

    with pytest.raises(MaterializeConflict):
        await _materialize(catalog, session, objects, catalogd=Racing(store))


@pytest.mark.asyncio
async def test_a_lost_chunk_object_rebuilds_the_session_instead_of_failing_forever(catalog, tmp_path):
    session = FakeSession(uuid4())
    _seed_session(catalog, session.session_id)
    for pos in range(CHUNK_ROWS * 2 + 5):
        session.event(f"e{pos}", _key(pos), "user" if pos % 10 == 0 else "assistant", str(pos))
    objects = ChunkObjects(tmp_path / "objects")
    store = CatalogStore(catalog)
    first = await _materialize(catalog, session, objects)
    chunks = store.read_transcript_chunks(session_id=str(session.session_id))["chunks"]
    assert len(chunks) == 3
    # The orphan sweep (or a disk) took a chunk the index still names.
    (tmp_path / "objects" / chunks[0]["object_path"]).unlink()
    session.event("e999", _key(999), "assistant", "after the loss")

    rebuilt = await _materialize(catalog, session, objects)
    assert rebuilt["reset"] is True and rebuilt["base_revision"] == first["revision"] < rebuilt["revision"]
    revision, stored = await read_stored_rows(session.session_id, catalogd=StoreCatalog(store), objects=objects)
    assert revision == rebuilt["revision"]
    # Every row the projection serves, the one written after the loss included.
    assert len([row for row in stored if not row.hidden]) == len(session.rows()) == CHUNK_ROWS * 2 + 6
    # Every object the index names now reads (read_stored_rows verified each one).
    assert len(store.read_transcript_chunks(session_id=str(session.session_id))["chunks"]) == 3


def test_writing_a_chunk_that_already_exists_makes_its_file_young_again(tmp_path):
    import os

    objects = ChunkObjects(tmp_path / "objects")
    session_id = str(uuid4())
    rows = [_row(index) for index in range(3)]
    fields, created = objects.put(session_id, rows)
    assert created
    path = tmp_path / "objects" / fields["object_path"]
    day_old = path.stat().st_mtime - 2 * 86_400
    os.utime(path, (day_old, day_old))
    again, created = objects.put(session_id, rows)
    assert not created and again["object_hash"] == fields["object_hash"]
    # The orphan sweep's 24 h age margin now covers the write that reused it.
    assert path.stat().st_mtime > day_old + 86_400
