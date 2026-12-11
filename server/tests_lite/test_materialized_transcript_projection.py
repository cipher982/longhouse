"""The materializer's projection run and chunk RPCs (control-plane spec transcript-replica.md).

``project_suffix`` runs the real workspace projection (``_page_items``) over a
fake page reader, so these tests prove the paging rule: pages cut back to turn
starts, with the cut row as a lookahead, give the same rows as one read of the
whole session, and a run from a turn boundary gives the whole read's rows from
that boundary on. The chunk RPCs run through a real catalogd.
"""

from __future__ import annotations

import copy
import json
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.services.materialized_transcript as materializer
import zerg.services.storage_v2_workspace as workspace
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import StorageSession
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.services.materialized_transcript import ChunkObjects
from zerg.services.materialized_transcript import materialize_session
from zerg.services.materialized_transcript import project_suffix
from zerg.services.materialized_transcript import read_stored_rows
from zerg.storage_v2.contracts import RenderDetailCursor
from zerg.storage_v2.contracts import render_detail_cursor_token
from zerg.storage_v2.contracts import render_event_tag
from zerg.storage_v2.materialized_transcript import cursor_order_key
from zerg.storage_v2.materialized_transcript import encode_order

EPOCH = UUID("018f0c3a-7b2d-7f10-8a11-000000000001")
GENERATION = UUID("018f0c3a-7b2d-7f10-8a11-000000000002")
T0 = 1_765_400_000_000_000


def _time(pos: int) -> int:
    return T0 + pos * 1_000


def _iso(time_us: int) -> datetime:
    return datetime.fromtimestamp(time_us / 1_000_000, tz=UTC)


class FakeHistory:
    """Render rows of one session, served by a page reader with the real reader's cursor rule."""

    def __init__(self, session_id: UUID) -> None:
        self.session_id = session_id
        self.events: list[dict] = []
        self.facts: list[dict] = []
        self.reads: list[tuple[int, int]] = []

    def add(self, event_id: str, role: str, text: str = "", *, tool_call_id: str | None = None, tool: bool = False) -> None:
        pos = len(self.events)
        cursor = RenderDetailCursor(
            session_id=self.session_id,
            render_generation=GENERATION,
            order_time_us=_time(pos),
            machine_id="cinder",
            provider="codex",
            opaque_source_id="rollout.jsonl",
            source_epoch=EPOCH,
            source_position=pos,
            event_subordinal=0,
            event_tag=render_event_tag(event_id),
        )
        self.events.append(
            {
                "event_id": event_id,
                "served_id": event_id,
                "cursor": render_detail_cursor_token(cursor),
                "timestamp": _iso(_time(pos)).isoformat(),
                "role": role,
                "content_text": text,
                "interaction_kind": None,
                "item": None,
                "tool_name": "Bash" if tool else None,
                "tool_input_json": {"command": "make test"} if tool else None,
                "tool_output_text": "ok" if role == "tool" else None,
                "tool_call_id": tool_call_id,
                "thread_id": None,
                "branch_kind": None,
                "raw_locator": {"source_envelope_id": "e" * 64, "raw_record_ordinal": 0, "source_position": pos, "event_subordinal": 0},
            }
        )

    def turn(self, n: int, *, finished: bool = True) -> None:
        self.add(f"u{n}", "user", f"prompt {n}")
        self.add(f"call{n}", "assistant", tool_call_id=f"c{n}", tool=True)
        if finished:
            self.add(f"result{n}", "tool", tool_call_id=f"c{n}", tool=True)
            self.add(f"reply{n}", "assistant", f"reply {n}")

    def key(self, event_id: str) -> tuple:
        return cursor_order_key(next(event["cursor"] for event in self.events if event["event_id"] == event_id))

    async def read_page(self, *, session_id, owner_id, cursor, anchor, limit, branch_mode, lane):
        # A materializer run reads off the lane the pages people open use.
        assert (session_id, owner_id, anchor, branch_mode, lane) == (self.session_id, "42", "start", "all", "background")
        after = cursor_order_key(cursor) if cursor is not None else None
        rest = [event for event in self.events if after is None or cursor_order_key(event["cursor"]) > after]
        self.reads.append((len(rest), limit))
        page = rest[:limit]
        return {
            "v": 2,
            "session_id": str(session_id),
            "generation_id": str(GENERATION),
            "branch_mode": "all",
            "events": copy.deepcopy(page),
            "next_cursor": page[-1]["cursor"] if page and len(rest) > limit else None,
            "has_more": len(rest) > limit,
            "total": len(self.events),
            "abandoned_events": 0,
        }


@pytest.fixture
def history(monkeypatch):
    history = FakeHistory(uuid4())
    session = SimpleNamespace(provider="codex", device_id=None, started_at=None, runtime_display=None, session_state=None)

    async def resolve(_catalogd, session_id, *, owner_id, timing, with_page=True):
        assert owner_id == 42
        storage = {"found": True, "session": {"current_render_generation": str(GENERATION), "owner_id": "42"}}
        return session_id, session, "1", storage, {"media_refs": []}

    async def provenance(_catalogd, _session_id, _storage):
        return [], list(history.facts)

    async def no_sleeps(*_args, **_kwargs):
        return []

    monkeypatch.setattr(workspace, "_catalogd_or_unavailable", lambda: object())
    monkeypatch.setattr(workspace, "_resolve_storage_v2_session", resolve)
    monkeypatch.setattr(workspace, "_session_provenance", provenance)
    monkeypatch.setattr(workspace, "_machine_sleeps", no_sleeps)
    monkeypatch.setattr(workspace, "read_storage_v2_session_events_page", history.read_page)
    return history


def _seed_facts(history: FakeHistory, *, api_error: bool = True) -> None:
    # Turn 1 ends after its reply, before turn 2's prompt: a seam a page cut falls on.
    history.facts.append(
        {
            "kind": "turn.duration",
            "at": _iso(_time(3) + 500),
            "source_position": 3,
            "source_epoch": str(EPOCH),
            "payload": {"duration_ms": 1200, "message_count": 4},
        }
    )
    if api_error:
        _seed_api_error(history)


def _seed_api_error(history: FakeHistory) -> None:
    # A provider error between turn 2's reply and turn 3's prompt, on no row of its own.
    history.facts.append(
        {
            "kind": "step.api_error",
            "at": _iso(_time(7) + 500),
            "source_position": 999,
            "source_epoch": str(EPOCH),
            "payload": {"error": "overloaded"},
        }
    )


def _summary(rows) -> list[tuple]:
    return [(row.projected_id, row.item["event"].get("tool_call_state"), row.item["event"].get("turn_end") is not None) for row in rows]


@pytest.mark.asyncio
async def test_pages_cut_at_turn_starts_equal_one_read_of_the_whole_session(history, monkeypatch):
    for n in (1, 2, 3):
        history.turn(n)
    history.turn(4, finished=False)
    _seed_facts(history)

    whole = await project_suffix(session_id=history.session_id, owner_id=42, boundary_key=None)
    assert len(history.reads) == 1
    assert _summary(whole.rows) == [
        ("u1", None, False),
        ("call1", "completed", False),
        ("result1", "completed", False),
        ("reply1", None, True),
        ("u2", None, False),
        ("call2", "completed", False),
        ("result2", "completed", False),
        ("reply2", None, False),
        ("fact:api_error:999", None, False),
        ("u3", None, False),
        ("call3", "completed", False),
        ("result3", "completed", False),
        ("reply3", None, False),
        ("u4", None, False),
        ("call4", "running", False),
    ]

    # Three events a page: no turn start fits, the page doubles, and every page ends at a turn.
    history.reads.clear()
    monkeypatch.setattr(materializer, "PAGE_EVENTS", 3)
    paged = await project_suffix(session_id=history.session_id, owner_id=42, boundary_key=None)
    assert [limit for _rest, limit in history.reads] == [3, 6, 3, 6, 3, 6]
    assert [row.item for row in paged.rows] == [row.item for row in whole.rows]
    assert paged.start is None

    # From turn 2's prompt: the whole read's rows from there on, nothing before it.
    history.reads.clear()
    suffix = await project_suffix(session_id=history.session_id, owner_id=42, boundary_key=history.key("u2"))
    assert suffix.start == encode_order(history.key("u2"))
    assert [row.item for row in suffix.rows] == [row.item for row in whole.rows[4:]]


async def _daemon_for(tmp_path: Path, session_id: UUID):
    root = Path("/tmp") / f"lhmt-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    engine = create_catalog_engine(root / "catalog.db")
    initialize_catalog_schema(engine)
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
                current_render_generation=str(GENERATION),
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
    engine.dispose()
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    return root, daemon, CatalogClient(root / "catalogd.sock")


async def _close(root: Path, daemon, client) -> None:
    await client.close()
    await daemon.close()
    for path in sorted(root.rglob("*"), reverse=True):
        path.unlink() if path.is_file() else path.rmdir()
    root.rmdir()


@pytest.mark.asyncio
async def test_chunk_rpcs_validate_swap_and_refuse_a_stale_base(tmp_path):
    session_id = uuid4()
    root, daemon, client = await _daemon_for(tmp_path, session_id)
    try:
        assert await client.call("storage.session.transcript_chunks.read.v2", {"session_id": str(session_id)}) == {
            "found": True,
            "deleted": False,
            "revision": 0,
            "chunks": [],
        }
        missing = await client.call("storage.session.transcript_chunks.read.v2", {"session_id": str(uuid4())})
        assert missing["found"] is False
        chunk = {
            "first_order": "a",
            "first_row_id": "u1",
            "last_order": "b",
            "last_row_id": "a1",
            "row_count": 2,
            "object_path": f"transcript/v1/{session_id}/ab/{'ab' * 32}.zst",
            "object_hash": "ab" * 32,
            "compressed_size": 10,
            "uncompressed_size": 20,
            "id_filter": "00" * 256,
            "pinned": False,
        }
        for bad in (
            {**chunk, "id_filter": "00" * 255},
            {**chunk, "pinned": 1},
            {**chunk, "object_path": f"render/v2/ab/{'ab' * 32}.zst"},
            {**chunk, "row_count": 0},
            {**chunk, "extra": 1},
        ):
            with pytest.raises(CatalogRemoteError) as error:
                await client.call(
                    "storage.session.transcript_chunks.write.v2",
                    {"session_id": str(session_id), "base_revision": 0, "delete_chunk_ids": [], "chunks": [bad]},
                )
            assert error.value.code == "invalid_request"
        written = await client.call(
            "storage.session.transcript_chunks.write.v2",
            {"session_id": str(session_id), "base_revision": 0, "delete_chunk_ids": [], "chunks": [chunk]},
        )
        assert written["conflict"] is False and written["revision"] > 0
        index = await client.call("storage.session.transcript_chunks.read.v2", {"session_id": str(session_id)})
        assert index["revision"] == written["revision"] and [c["version"] for c in index["chunks"]] == [written["revision"]]
        stale = await client.call(
            "storage.session.transcript_chunks.write.v2",
            {"session_id": str(session_id), "base_revision": 0, "delete_chunk_ids": [], "chunks": [chunk]},
        )
        assert stale == {"conflict": True, "revision": written["revision"]}
        swapped = await client.call(
            "storage.session.transcript_chunks.write.v2",
            {
                "session_id": str(session_id),
                "base_revision": written["revision"],
                "delete_chunk_ids": [index["chunks"][0]["chunk_id"]],
                "chunks": [{**chunk, "row_count": 3}],
            },
        )
        after = await client.call("storage.session.transcript_chunks.read.v2", {"session_id": str(session_id)})
        assert [(c["row_count"], c["version"]) for c in after["chunks"]] == [(3, swapped["revision"])]
    finally:
        await _close(root, daemon, client)


@pytest.mark.asyncio
async def test_materialize_session_end_to_end_through_catalogd(history, tmp_path, monkeypatch):
    monkeypatch.setattr(materializer, "PAGE_EVENTS", 3)
    history.turn(1)
    history.turn(2, finished=False)
    _seed_facts(history, api_error=False)
    root, daemon, client = await _daemon_for(tmp_path, history.session_id)
    objects = ChunkObjects(tmp_path / "objects")
    try:
        first = await materialize_session(history.session_id, None, catalogd=client, objects=objects)
        assert first["base_revision"] == 0 and [row["id"] for row in first["rows"]] == [
            "u1",
            "call1",
            "result1",
            "reply1",
            "u2",
            "call2",
        ]
        assert all(row["version"] == first["revision"] and row["body"]["event"]["cursor"] is None for row in first["rows"])
        reply1 = next(row for row in first["rows"] if row["id"] == "reply1")
        assert reply1["body"]["event"]["turn_end"]["duration_ms"] == 1200

        # Turn 2's call completes and turn 3 starts: the writer names the first new row.
        history.add("result2", "tool", tool_call_id="c2", tool=True)
        history.add("reply2", "assistant", "reply 2")
        history.turn(3, finished=False)
        _seed_api_error(history)
        history.reads.clear()
        second = await materialize_session(history.session_id, history.key("result2"), catalogd=client, objects=objects)
        assert second["base_revision"] == first["revision"] and second["revision"] > first["revision"]
        changed = {row["id"]: row for row in second["rows"]}
        assert set(changed) == {"call2", "result2", "reply2", "fact:api_error:999", "u3", "call3"}
        assert changed["call2"]["body"]["event"]["tool_call_state"] == "completed"
        # The run started at turn 2's prompt, not at the session start.
        first_read_rest, _limit = history.reads[0]
        assert first_read_rest == len(history.events) - 4

        revision, stored = await read_stored_rows(history.session_id, catalogd=client, objects=objects)
        assert revision == second["revision"]
        assert [row.id for row in stored] == [
            "u1",
            "call1",
            "result1",
            "reply1",
            "u2",
            "call2",
            "result2",
            "reply2",
            "fact:api_error:999",
            "u3",
            "call3",
        ]
        assert (await materialize_session(history.session_id, history.key("call3"), catalogd=client, objects=objects))["rows"] == []
    finally:
        await _close(root, daemon, client)


# ---------------------------------------------------------------- first materialization of a large Claude session


def _claude_generation(session_id: UUID, *, objects: int, events_per_object: int, turn_events: int):
    """A Claude render generation served by the real page reader: (manifests, decoded objects by path)."""
    from zerg.storage_v2.render_objects import RenderObjectSpec
    from zerg.storage_v2.render_objects import RenderRecord

    manifests, decoded = [], {}
    position = 0
    for index in range(objects):
        records = []
        for _ in range(events_per_object):
            role = "user" if position % turn_events == 0 else "assistant"
            records.append(
                RenderRecord(
                    event_id=f"ev-{position}",
                    order_time_us=T0 + position * 1_000,
                    source_position=position,
                    event_subordinal=0,
                    role=role,
                    content_text=f"{role} {position}",
                    parent_uuid=f"parent-{position}" if role == "user" else None,
                )
            )
            position += 1
        spec = RenderObjectSpec(
            session_id=session_id,
            render_generation=GENERATION,
            parser_revision="engine-parser-v7",
            ordering_revision="semantic-order-v2",
            machine_id="cinder",
            provider="claude",
            opaque_source_id="claude/session.jsonl",
            source_epoch=EPOCH,
            source_envelope_id=f"{index + 1000:064x}",
            records=tuple(records),
        )
        path = f"render-{index}.zst"
        decoded[path] = SimpleNamespace(spec=spec, object_hash=f"{index:064x}")

        def key(record):
            return [record.order_time_us, "cinder", "claude", "claude/session.jsonl", str(EPOCH), record.source_position, 0]

        manifests.append(
            {
                "object_id": index + 1,
                "object_path": path,
                "object_hash": f"{index:064x}",
                "source_envelope_id": f"{index + 1000:064x}",
                "first_order_key": json.dumps(key(records[0])),
                "last_order_key": json.dumps(key(records[-1])),
                "event_count": len(records),
                "uncompressed_size": 1_000,
                "compressed_size": 300,
            }
        )
    return manifests, decoded


@pytest.mark.asyncio
async def test_first_materialization_of_a_claude_session_decodes_each_object_about_once(monkeypatch):
    """A start-anchored Claude read decodes its whole manifest window; pages that use the whole window keep the pass linear."""
    import zerg.routers.agents_storage_v2 as storage_router

    session_id = uuid4()
    objects, per_object, window = 400, 8, 50
    manifests, decoded = _claude_generation(session_id, objects=objects, events_per_object=per_object, turn_events=16)
    monkeypatch.setattr(storage_router, "_RENDER_MANIFEST_LIMIT", window)

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "storage.session.render_manifest.v2" and params["anchor"] == "start"
            after = json.loads(params["after_order_key"]) if params["after_order_key"] else None
            selected = [item for item in manifests if after is None or json.loads(item["last_order_key"]) > after]
            if params.get("object_cursor"):
                edge = json.loads(params["object_cursor"])
                selected = [item for item in selected if [*json.loads(item["first_order_key"]), str(item["object_id"])] > edge]
            page = selected[: params["limit"]]
            return {
                "found": True,
                "current_generation_id": str(GENERATION),
                "generation": {
                    "generation_id": str(GENERATION),
                    "event_count": objects * per_object,
                    "first_order_key": manifests[0]["first_order_key"],
                },
                "abandoned_events": 0,
                "objects": page,
                "objects_truncated": len(selected) > len(page),
            }

    class RenderPool:
        reads = 0

        async def read_many(self, items, **kwargs):
            assert kwargs["lane"] == "background"
            return [await self.read(path, object_hash, **kwargs) for path, object_hash in items]

        async def read(self, path, *_args, **_kwargs):
            RenderPool.reads += 1
            return decoded[path]

    class Cache:
        puts = 0

        def get(self, *_args):
            return None

        def put(self, *_args):
            Cache.puts += 1

    RenderPool.decoded_cache = Cache()

    session = SimpleNamespace(provider="claude", device_id=None, started_at=None, runtime_display=None, session_state=None)

    async def resolve(_catalogd, sid, *, owner_id, timing, with_page=True):
        storage = {"found": True, "session": {"current_render_generation": str(GENERATION), "owner_id": "42"}}
        return sid, session, "1", storage, {"media_refs": []}

    async def provenance(*_args):
        return [], []

    async def no_sleeps(*_args, **_kwargs):
        return []

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: Catalog())
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: RenderPool())
    monkeypatch.setattr(workspace, "_catalogd_or_unavailable", lambda: object())
    monkeypatch.setattr(workspace, "_resolve_storage_v2_session", resolve)
    monkeypatch.setattr(workspace, "_session_provenance", provenance)
    monkeypatch.setattr(workspace, "_machine_sleeps", no_sleeps)
    monkeypatch.setattr(materializer, "PAGE_EVENTS", 100)

    # Before: a Claude page of PAGE_EVENTS events still decoded its whole window.
    monkeypatch.setattr(materializer, "CLAUDE_PAGE_EVENTS", 100)
    RenderPool.reads = 0
    paged = await project_suffix(session_id=session_id, owner_id=42, boundary_key=None)
    before = RenderPool.reads

    monkeypatch.setattr(materializer, "CLAUDE_PAGE_EVENTS", 1_000_000)
    RenderPool.reads = 0
    whole = await project_suffix(session_id=session_id, owner_id=42, boundary_key=None)
    after = RenderPool.reads

    assert len(whole.rows) == objects * per_object
    assert [row.item for row in whole.rows] == [row.item for row in paged.rows]
    # Measured: about 4x the objects before (each 100-event page decoded a 50-object
    # window of 400 events), about 1x after (the cut-off last turn is read twice).
    assert before >= 3.5 * objects, before
    assert after <= 1.1 * objects, after
    # Background reads leave the cache the pages people open share as they found it.
    assert Cache.puts == 0
