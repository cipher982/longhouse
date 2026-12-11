"""A served row id is unique within its session (transcript-revision-sync.md, "Row identity").

The engine mints positional ids (Antigravity step indexes, Codex offsets) that
are unique only within one source file, and a session can hold several. The
clients keep one row per id, so a repeated id hid rows: on david010 one
Antigravity session served 918 rows under 575 ids and showed 19 of its 51
prompts. These tests page a multi-source session through the real reader.
"""

from __future__ import annotations

import json
from dataclasses import replace
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest

import zerg.routers.agents_storage_v2 as storage_router
from zerg.services.storage_v2_turn_index import build_turns
from zerg.storage_v2.contracts import decode_render_detail_cursor_token
from zerg.storage_v2.contracts import render_event_tag
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.row_identity import primary_source
from zerg.storage_v2.row_identity import served_row_id

BASE_US = 1_795_362_861_000_000
PARENT = "path-sha256:parent"
WORKERS = ("path-sha256:worker-a", "path-sha256:worker-b")
TWIN = "path-sha256:twin"


def _steps(source: str, start_us: int, prompts: list[str]) -> list[tuple[str, RenderRecord]]:
    """One Antigravity-style transcript: each prompt at step 2n, its reply at 2n+1, ids by step only."""
    rows = []
    for index, prompt in enumerate(prompts):
        at = start_us + index * 10_000_000
        rows.append(
            (
                source,
                RenderRecord(
                    event_id=f"antigravity-step-{2 * index}-user",
                    order_time_us=at,
                    source_position=index * 200,
                    event_subordinal=0,
                    role="user",
                    content_text=prompt,
                ),
            )
        )
        rows.append(
            (
                source,
                RenderRecord(
                    event_id=f"antigravity-step-{2 * index + 1}-content",
                    order_time_us=at + 1_000_000,
                    source_position=index * 200 + 100,
                    event_subordinal=0,
                    role="assistant",
                    content_text=f"done: {prompt}",
                ),
            )
        )
    return rows


class _Session:
    """A fake catalog and render pool serving one generation of small objects, the way the real ones page."""

    def __init__(self, rows: list[tuple[str, RenderRecord]], *, rows_per_object: int = 3) -> None:
        self.session_id = uuid4()
        self.generation_id = uuid4()
        self.epoch = {source: uuid4() for source, _ in rows}
        self.specs: dict[str, RenderObjectSpec] = {}
        self.manifests: list[dict] = []
        by_source: dict[str, list[RenderRecord]] = {}
        for source, record in rows:
            by_source.setdefault(source, []).append(record)
        for source, records in by_source.items():
            records.sort(key=lambda record: (record.order_time_us, record.source_position))
            for start in range(0, len(records), rows_per_object):
                chunk = tuple(records[start : start + rows_per_object])
                object_hash = f"{len(self.specs):064x}"
                spec = RenderObjectSpec(
                    session_id=self.session_id,
                    render_generation=self.generation_id,
                    parser_revision="engine-parser-v13",
                    ordering_revision="semantic-order-v2",
                    machine_id="cinder",
                    provider="antigravity",
                    opaque_source_id=source,
                    source_epoch=self.epoch[source],
                    source_envelope_id=object_hash,
                    records=chunk,
                )
                self.specs[object_hash] = spec
                self.manifests.append(
                    {
                        "object_id": object_hash,
                        "object_path": object_hash,
                        "object_hash": object_hash,
                        "source_envelope_id": object_hash,
                        "first_order_key": json.dumps(self._key(spec, chunk[0])),
                        "last_order_key": json.dumps(self._key(spec, chunk[-1])),
                    }
                )
        self.first_order_key = min((m["first_order_key"] for m in self.manifests), key=json.loads)
        self.event_count = len(rows)

    @staticmethod
    def _key(spec: RenderObjectSpec, record: RenderRecord) -> list:
        return [
            record.order_time_us,
            spec.machine_id,
            spec.provider,
            spec.opaque_source_id,
            str(spec.source_epoch),
            record.source_position,
            record.event_subordinal,
        ]

    async def call(self, method, params, *, timeout_seconds=None):
        assert method == "storage.session.render_manifest.v2"
        anchor = params["anchor"]
        edge = "last_order_key" if anchor == "tail" else "first_order_key"
        objects = sorted(self.manifests, key=lambda m: (json.loads(m[edge]), m["object_id"]), reverse=anchor == "tail")
        if params["after_order_key"] is not None:
            after = json.loads(params["after_order_key"])
            objects = [m for m in objects if json.loads(m["last_order_key"]) > after]
        if params["before_order_key"] is not None:
            before = json.loads(params["before_order_key"])
            objects = [m for m in objects if json.loads(m["first_order_key"]) < before]
        if params.get("object_cursor") is not None:
            cursor = json.loads(params["object_cursor"])
            position = [m["object_id"] for m in objects].index(cursor[-1])
            objects = objects[position + 1 :]
        return {
            "found": True,
            "current_generation_id": str(self.generation_id),
            "generation": {
                "generation_id": str(self.generation_id),
                "event_count": self.event_count,
                "first_order_key": self.first_order_key,
            },
            "abandoned_events": 0,
            "objects": objects[: params["limit"]],
            "objects_truncated": len(objects) > params["limit"],
        }

    async def read_many(self, items, **_kwargs):
        return [SimpleNamespace(spec=self.specs[path], object_hash=path, payload_hash=path) for path, _ in items]

    async def page_all(self, *, anchor: str, limit: int) -> list[dict]:
        events: list[dict] = []
        cursor = None
        while True:
            page = await storage_router.read_storage_v2_session_events_page(
                session_id=self.session_id, owner_id="1", cursor=cursor, anchor=anchor, limit=limit
            )
            events = [*page["events"], *events] if anchor == "tail" else [*events, *page["events"]]
            if not page["has_more"]:
                return events
            cursor = page["next_cursor"]


@pytest.fixture
def serve(monkeypatch):
    def install(session: _Session) -> _Session:
        monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: session)
        monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: session)
        return session

    return install


def _workers_session() -> tuple[_Session, list[str]]:
    parent_prompts = [f"parent prompt {n}" for n in range(4)]
    worker_prompts = {source: [f"{source} task {n}" for n in range(3)] for source in WORKERS}
    rows = _steps(PARENT, BASE_US, parent_prompts)
    for offset, source in enumerate(WORKERS):
        # Both workers start in the same second, as parallel workers do.
        rows += _steps(source, BASE_US + 15_000_000 + offset, worker_prompts[source])
    prompts = parent_prompts + [prompt for source in WORKERS for prompt in worker_prompts[source]]
    return _Session(rows), prompts


@pytest.mark.asyncio
@pytest.mark.parametrize("anchor", ["tail", "start"])
@pytest.mark.parametrize("limit", [1, 4, 7, 100])
async def test_serving_never_repeats_an_id_in_a_session_and_shows_every_row(serve, anchor, limit):
    session, prompts = _workers_session()
    serve(session)

    events = await session.page_all(anchor=anchor, limit=limit)

    served_ids = [event["served_id"] for event in events]
    assert len(served_ids) == len(set(served_ids)) == session.event_count
    assert sorted(event["content_text"] for event in events if event["role"] == "user") == sorted(prompts)
    # The primary source keeps the engine id; the others name their source.
    parent_ids = {event["served_id"] for event in events if event["served_id"] == event["event_id"]}
    assert len(parent_ids) == 8
    assert all(event["served_id"].startswith("src-") for event in events if event["served_id"] not in parent_ids)


@pytest.mark.asyncio
async def test_a_served_id_is_the_same_in_every_read_and_cursors_still_name_their_row(serve):
    session, _ = _workers_session()
    serve(session)

    tail = await session.page_all(anchor="tail", limit=3)
    start = await session.page_all(anchor="start", limit=5)

    assert [event["served_id"] for event in tail] == [event["served_id"] for event in start]
    for event in tail:
        cursor = decode_render_detail_cursor_token(event["cursor"])
        # The cursor's tag stays on the engine id, so cursors minted before
        # served ids named their source still resolve (event bodies, rebuilds).
        assert cursor.event_tag == render_event_tag(event["event_id"])
        row = await storage_router.read_storage_v2_row_at_cursor(session_id=session.session_id, owner_id="1", cursor=cursor)
        assert row is not None and row["served_id"] == event["served_id"]


@pytest.mark.asyncio
@pytest.mark.parametrize("limit", [1, 2, 3, 5, 100])
async def test_a_copy_of_a_primary_row_in_another_source_is_served_once(serve, limit):
    # The same conversation shipped from a second file (a resumed Claude
    # conversation copies the earlier messages the same way): same ids, same
    # times. Clients used to fold the copies by id; the server does now.
    prompts = [f"prompt {n}" for n in range(5)]
    rows = _steps(PARENT, BASE_US, prompts) + _steps(TWIN, BASE_US, prompts[:3])
    rows += _steps(TWIN, BASE_US + 100_000_000, ["only in the second file"])
    session = serve(_Session(rows))

    for anchor in ("tail", "start"):
        events = await session.page_all(anchor=anchor, limit=limit)
        served_ids = [event["served_id"] for event in events]
        assert len(served_ids) == len(set(served_ids))
        assert [event["content_text"] for event in events if event["role"] == "user"] == [*prompts, "only in the second file"]
        assert all(event["served_id"] == event["event_id"] for event in events[:-2])


def test_a_single_source_session_keeps_every_engine_id():
    primary = primary_source(json.dumps([BASE_US, "cinder", "codex", "rollout.jsonl", str(UUID(int=1)), 0, 0]))
    assert served_row_id("line-42", machine_id="cinder", opaque_source_id="rollout.jsonl", primary=primary) == "line-42"
    assert served_row_id("line-42", machine_id="cinder", opaque_source_id="other.jsonl", primary=primary).startswith("src-")
    assert served_row_id("line-42", machine_id="cube-ws", opaque_source_id="rollout.jsonl", primary=None) == "line-42"


def test_the_turn_index_serves_each_turn_under_its_row_id():
    def entry(source: str, event_id: str, at: int, preview: str) -> dict:
        return {
            "event_id": event_id,
            "order_key": [at, "cinder", "antigravity", source, str(UUID(int=1)), at % 1000, 0],
            "turn": True,
            "preview": preview,
        }

    primary = ("cinder", PARENT)
    turns = build_turns(
        [
            entry(PARENT, "antigravity-step-0-user", 1_000, "parent"),
            entry(WORKERS[0], "antigravity-step-0-user", 2_000, "worker"),
            entry(TWIN, "antigravity-step-0-user", 1_000, "parent"),
        ],
        infer_parent_branches=False,
        primary=primary,
    )

    assert [turn["preview"] for turn in turns] == ["parent", "worker"]
    assert turns[0]["event_id"] == "antigravity-step-0-user"
    assert turns[1]["event_id"] == served_row_id(
        "antigravity-step-0-user", machine_id="cinder", opaque_source_id=WORKERS[0], primary=primary
    )


@pytest.mark.asyncio
@pytest.mark.parametrize("limit", [1, 2, 3, 100])
async def test_a_record_one_source_wrote_twice_is_served_once(serve, limit):
    # Claude can write one message at several offsets of its file, same uuid and time.
    rows = _steps(PARENT, BASE_US, ["prompt 0", "prompt 1"])
    copied = rows[1][1]
    rows.append((PARENT, replace(copied, source_position=150)))
    session = serve(_Session(rows))

    for anchor in ("tail", "start"):
        events = await session.page_all(anchor=anchor, limit=limit)
        assert [event["served_id"] for event in events] == [record.event_id for _, record in rows[:4]]


def test_the_turn_index_names_a_repeated_id_by_its_place_as_the_reader_does():
    def entry(event_id: str, at: int, position: int) -> dict:
        return {
            "event_id": event_id,
            "order_key": [at, "cinder", "gemini", PARENT, str(UUID(int=1)), position, 0],
            "turn": True,
            "preview": str(at),
        }

    turns = build_turns([entry("u-1", 1_000, 0), entry("u-1", 2_000, 0)], infer_parent_branches=False, primary=("cinder", PARENT))

    assert [turn["event_id"] for turn in turns] == ["u-1", "pos-0.0:u-1"]
