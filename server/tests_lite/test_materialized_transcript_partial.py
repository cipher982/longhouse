"""A live commit reads only the chunks it needs, and still writes what a whole read would.

Control-plane spec transcript-replica.md, contract 3. A session of 200 chunks
is materialized once; each later commit must read the chunks from its turn
boundary to the head plus the few elsewhere its diff can touch (a stored id a
new row would take, a session-scoped row, a provider notice hidden
session-wide, the chunk a row placed before the window lands in), and end
with exactly the rows a one-pass materialization of the same session stores.
Also: Claude branch reach-back, and orphan cleanup after a refused write and
after a session is deleted.
"""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

from tests_lite.test_materialized_transcript import FakeSession
from tests_lite.test_materialized_transcript import StoreCatalog
from tests_lite.test_materialized_transcript import _as_wire
from tests_lite.test_materialized_transcript import _event_item
from tests_lite.test_materialized_transcript import _key
from tests_lite.test_materialized_transcript import _seed_session
from tests_lite.test_materialized_transcript import _visible
from tests_lite.test_materialized_transcript import _window_key
from tests_lite.test_materialized_transcript import apply_change_set
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.services.materialized_transcript import ChunkObjects
from zerg.services.materialized_transcript import materialize_session
from zerg.services.materialized_transcript import read_stored_rows
from zerg.storage_v2.materialized_transcript import CHUNK_ROWS
from zerg.storage_v2.materialized_transcript import CURRENT_TURN
from zerg.storage_v2.materialized_transcript import ServedRow
from zerg.storage_v2.materialized_transcript import Suffix
from zerg.storage_v2.materialized_transcript import branch_reach_back
from zerg.storage_v2.materialized_transcript import filter_may_hold
from zerg.storage_v2.materialized_transcript import id_filter
from zerg.storage_v2.materialized_transcript import plan_changes
from zerg.storage_v2.materialized_transcript import rechunk

TURN_ROWS = 40
TURNS = 320  # 12,800 rows, 200 chunks


class RepeatingSession(FakeSession):
    """A fake session whose source can write one engine id twice (FakeSession keys rows by engine id)."""

    def __init__(self, session_id) -> None:
        super().__init__(session_id)
        self.repeats: list[tuple[str, tuple, str]] = []

    def rows(self):
        rows = super().rows()
        for engine_id, key, text in self.repeats:
            item = _event_item(self.session_id, engine_id, key, "assistant", text)
            rows.append((key, ServedRow(item=item, key=key, engine_id=engine_id)))
        rows.sort(key=lambda pair: (pair[0][0], pair[0][1:] if pair[1].key is not None else ("\uffff",)))
        return rows


@pytest.fixture
def catalog(tmp_path: Path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    yield engine
    engine.dispose()


def _turn(session: FakeSession, turn: int) -> tuple:
    base = turn * TURN_ROWS
    session.event(f"u{turn}", _key(base), "user", f"prompt {turn}")
    for offset in range(1, TURN_ROWS):
        session.event(f"e{base + offset}", _key(base + offset), "assistant", f"reply {turn}.{offset}")
    return _key(base)


async def _run(engine, session: FakeSession, objects: ChunkObjects, from_key=None, **kwargs):
    return await materialize_session(
        session.session_id,
        from_key,
        owner_id=42,
        catalogd=StoreCatalog(CatalogStore(engine)),
        objects=objects,
        project=session.project,
        **kwargs,
    )


def _one_pass(session: FakeSession):
    return plan_changes([], Suffix(start=None, rows=[row for _key_, row in session.rows()]))


def test_a_chunk_filter_never_misses_and_rarely_lies():
    keys = [f"row-{index}" for index in range(CHUNK_ROWS)]
    data = id_filter(keys)
    assert all(filter_may_hold(data, key) for key in keys)
    false_hits = sum(filter_may_hold(data, f"other-{index}") for index in range(20_000))
    assert false_hits <= 5  # expected about 0.25 at 1.2e-5 a probe


@pytest.mark.asyncio
async def test_a_live_commit_reads_only_the_chunks_near_its_turn(catalog, tmp_path):
    session = RepeatingSession(uuid4())
    _seed_session(catalog, session.session_id)
    for turn in range(TURNS):
        _turn(session, turn)
    objects = ChunkObjects(tmp_path / "objects")
    replica: dict[str, Any] = {"revision": 0, "rows": {}, "from": None}
    first = await _run(catalog, session, objects)
    assert len(first["rows"]) == TURNS * TURN_ROWS
    assert apply_change_set(replica, first) == "applied"
    chunk_count = len(CatalogStore(catalog).read_transcript_chunks(session_id=str(session.session_id))["chunks"])
    assert chunk_count == TURNS * TURN_ROWS // CHUNK_ROWS == 200

    # An append to the newest turn: the head chunk and the one its turn starts in.
    session.event("tail-1", _key(TURNS * TURN_ROWS), "assistant", "more")
    objects.reads = 0
    appended = await _run(catalog, session, objects, _key(TURNS * TURN_ROWS))
    assert [row["id"] for row in appended["rows"]] == ["tail-1"]
    assert objects.reads <= 2
    assert apply_change_set(replica, appended) == "applied"

    # A new turn whose engine id repeats a row stored 300 turns back: the
    # filter finds that chunk, and the new row is named as a whole read names it.
    start = _turn(session, TURNS + 1)
    session.repeats.append(("e41", _key(10**6, time_us=_key((TURNS + 2) * TURN_ROWS)[0]), "again"))
    objects.reads = 0
    repeat = await _run(catalog, session, objects, start)
    assert objects.reads <= 4
    assert "pos-" in next(row["id"] for row in repeat["rows"] if row["body"]["event"]["content_text"] == "again")
    assert apply_change_set(replica, repeat) == "applied"

    # A send from turn 3 failed: a session-scoped row placed 300 turns before the window.
    session.synthesized["receipt:r-3:failure"] = (_key(3 * TURN_ROWS)[0] + 5, "Send failed", True)
    objects.reads = 0
    failed = await _run(catalog, session, objects, CURRENT_TURN)
    assert [row["id"] for row in failed["rows"]] == ["receipt:r-3:failure"]
    assert objects.reads <= 4
    assert apply_change_set(replica, failed) == "applied"

    # The failure is retried and gone: the pinned chunk is read, the row hidden.
    del session.synthesized["receipt:r-3:failure"]
    objects.reads = 0
    cleared = await _run(catalog, session, objects, CURRENT_TURN)
    assert [(row["id"], row.get("hidden")) for row in cleared["rows"]] == [("receipt:r-3:failure", True)]
    assert objects.reads <= 4
    assert apply_change_set(replica, cleared) == "applied"

    # Nothing new: the head turn's chunks only.
    objects.reads = 0
    idle = await _run(catalog, session, objects, CURRENT_TURN)
    assert idle["rows"] == [] and objects.reads <= 2

    revision, stored = await read_stored_rows(session.session_id, catalogd=StoreCatalog(CatalogStore(catalog)), objects=objects)
    assert _visible(stored) == _visible(_one_pass(session))
    assert replica["revision"] == revision
    assert sorted(replica["rows"].values(), key=_window_key) == [_as_wire(row) for row in stored]
    # Chunks still partition the rows: no chunk starts inside another.
    index = CatalogStore(catalog).read_transcript_chunks(session_id=str(session.session_id))["chunks"]
    places = [((chunk["first_order"], chunk["first_row_id"]), (chunk["last_order"], chunk["last_row_id"])) for chunk in index]
    assert all(places[i][1] < places[i + 1][0] for i in range(len(places) - 1))


def test_reach_back_finds_the_earliest_sibling_before_the_boundary():
    entries = [
        {"order_key": list(_key(0)), "parent_uuid": "root"},
        {"order_key": list(_key(10)), "parent_uuid": "p1"},
        {"order_key": list(_key(20)), "parent_uuid": "p2"},
        {"order_key": list(_key(30)), "parent_uuid": "p1"},
        {"order_key": list(_key(40)), "parent_uuid": None},
    ]
    assert branch_reach_back(entries, _key(25)) == _key(10)
    assert branch_reach_back(entries, _key(35)) is None
    assert branch_reach_back(entries, _key(0)) is None


@pytest.mark.asyncio
async def test_a_claude_rewind_reaches_back_to_the_sibling_it_abandons(catalog, tmp_path):
    """The later prompt's suffix starts at the earlier sibling, so the projection sees both and abandons the first."""
    session = FakeSession(uuid4())
    _seed_session(catalog, session.session_id)
    parents = {}
    for turn in range(6):
        parents[f"u{turn}"] = f"p{turn}"
        _turn(session, turn)
    objects = ChunkObjects(tmp_path / "objects")
    await _run(catalog, session, objects, provider="claude")

    # A rewind: prompt u6 has u2's parent. A whole read marks u2 abandoned.
    rewind = _turn(session, 6)
    parents["u6"] = "p2"

    def project_with_branches(**kwargs):
        async def run():
            suffix = await session.project(**kwargs)
            served = {row.engine_id for row in suffix.rows if row.engine_id}
            rows = []
            for row in suffix.rows:
                if row.engine_id == "u2" and "u6" in served:
                    item = {**row.item, "event": {**row.item["event"], "branch_kind": "abandoned"}}
                    row = type(row)(item=item, key=row.key, engine_id=row.engine_id)
                rows.append(row)
            return Suffix(start=suffix.start, rows=rows, hidden_positions=suffix.hidden_positions)

        return run()

    async def entries(_catalogd, session_id, owner_id):
        assert session_id == session.session_id and owner_id == 42
        return [{"order_key": list(session.events[name][0]), "parent_uuid": parent} for name, parent in parents.items()]

    session.projections.clear()
    result = await materialize_session(
        session.session_id,
        rewind,
        owner_id=42,
        provider="claude",
        catalogd=StoreCatalog(CatalogStore(catalog)),
        objects=objects,
        project=project_with_branches,
        parent_entries=entries,
    )
    assert session.projections == [_key(5 * TURN_ROWS), _key(2 * TURN_ROWS)]
    changed = {row["id"]: row for row in result["rows"]}
    assert changed["u2"]["body"]["event"]["branch_kind"] == "abandoned"
    assert "u6" in changed

    # A later commit in the same turn has no new prompt: no turn index read, no reach-back.
    session.event("tail", _key(7 * TURN_ROWS), "assistant", "after the rewind")

    async def no_entries(*_args):
        raise AssertionError("no new user row, no turn index read")

    session.projections.clear()
    await materialize_session(
        session.session_id,
        _key(7 * TURN_ROWS),
        owner_id=42,
        provider="claude",
        catalogd=StoreCatalog(CatalogStore(catalog)),
        objects=objects,
        project=project_with_branches,
        parent_entries=no_entries,
    )
    assert session.projections == [rewind]


@pytest.mark.asyncio
async def test_a_refused_write_deletes_only_the_objects_nothing_names(catalog, tmp_path):
    session = FakeSession(uuid4())
    _seed_session(catalog, session.session_id)
    session.event("u1", _key(0), "user", "hi")
    objects = ChunkObjects(tmp_path / "objects")
    store = CatalogStore(catalog)
    await _run(catalog, session, objects)
    session.event("a1", _key(1), "assistant", "hello")

    catalogd = StoreCatalog(store)

    def other_writer():
        # Another process stores a different head first, so this run's object is never named;
        # and the session moves again before the retry, so the retry writes other bytes.
        index = store.read_transcript_chunks(session_id=str(session.session_id))
        other = FakeSession(session.session_id)
        other.events = {**session.events, "a1": (_key(1), "assistant", "hello from elsewhere", {})}
        chunks = [objects.get(str(session.session_id), chunk) for chunk in index["chunks"]]
        changed = plan_changes([row for chunk in chunks for row in chunk.rows], Suffix(start=None, rows=[row for _k, row in other.rows()]))
        plan = rechunk(chunks, changed)
        store.write_transcript_chunks(
            session_id=str(session.session_id),
            base_revision=index["revision"],
            delete_chunk_ids=tuple(chunk.chunk_id for chunk in plan.delete),
            chunks=tuple(objects.put(str(session.session_id), rows)[0] for rows in plan.write),
        )
        session.event("a1", _key(1), "assistant", "hello, finally")

    catalogd.before_write = other_writer
    await materialize_session(session.session_id, _key(1), owner_id=42, catalogd=catalogd, objects=objects, project=session.project)
    named = {chunk["object_path"] for chunk in store.read_transcript_chunks(session_id=str(session.session_id))["chunks"]}
    on_disk = {str(path.relative_to(tmp_path / "objects")) for path in (tmp_path / "objects" / "transcript").rglob("*.zst")}
    # Left: the first run's chunk (replaced, for the sweep), the other writer's, and the retry's; not the refused one.
    assert named <= on_disk
    assert len(on_disk) == 3


@pytest.mark.asyncio
async def test_deleting_a_session_drops_its_chunk_index_and_the_sweep_takes_its_objects(catalog, tmp_path):
    from zerg.services.render_reclaim import sweep_orphan_transcript_files

    session = FakeSession(uuid4())
    _seed_session(catalog, session.session_id)
    for turn in range(3):
        _turn(session, turn)
    objects = ChunkObjects(tmp_path / "objects")
    store = CatalogStore(catalog)
    await _run(catalog, session, objects)
    keep = FakeSession(uuid4())
    _seed_session(catalog, keep.session_id)
    _turn(keep, 0)
    await _run(catalog, keep, objects)
    assert store.read_transcript_chunks(session_id=str(session.session_id))["chunks"]

    store.delete_storage_session(session_id=session.session_id, deletion_id=uuid4(), reason="test", deleted_at=datetime.now(UTC))
    assert store.select_transcript_chunks(session_id=str(session.session_id), since=("", ""))["found"] is False
    from sqlalchemy import func
    from sqlalchemy import select

    from zerg.catalogd.models import TranscriptChunk

    with catalog.connect() as connection:
        left = connection.execute(
            select(func.count()).where(TranscriptChunk.__table__.c.session_id == str(session.session_id))
        ).scalar_one()
    assert left == 0

    sweep = await sweep_orphan_transcript_files(StoreCatalog(store), objects.store, root=tmp_path / "objects", min_age_seconds=0)
    assert sweep["orphans"] == 2 and sweep["files_deleted"] == 2 and sweep["error"] is None
    assert not list((tmp_path / "objects" / "transcript" / "v1" / str(session.session_id)).rglob("*.zst"))
    assert list((tmp_path / "objects" / "transcript" / "v1" / str(keep.session_id)).rglob("*.zst"))
