"""What one search projection costs the catalog, against real catalogd and searchd.

A session appended to for days re-projected every render object on every
revision: the projector paged full manifests 100 at a time, and each page
re-counted the whole snapshot. On dogfood a 14.7k-object session cost about 150
catalog reads per revision. These tests pin the cost of "one object appended to
a large session" and prove the incremental result is byte-for-byte the state a
from-scratch projection builds.
"""

from __future__ import annotations

import shutil
import sqlite3
from collections import Counter
from contextlib import AsyncExitStack
from contextlib import asynccontextmanager
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import UUID
from uuid import uuid4

import pytest

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import SEARCH_REPROJECT_SETTLE
from zerg.searchd.server import SearchDaemon
from zerg.services.search_v2_projector import SearchV2Projector
from zerg.storage_v2.raw_objects import RawObjectSpec
from zerg.storage_v2.raw_objects import RawRecord
from zerg.storage_v2.raw_objects import seal_raw_object
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.render_objects import read_render_object
from zerg.storage_v2.render_objects import seal_render_object

RPC_TIMEOUT_SECONDS = 10.0
# More than one page of the old 100-object manifest listing, so a paging
# projector would make a second read where this one makes none.
BASE_OBJECTS = 110


class _CountingClient:
    def __init__(self, inner: CatalogClient) -> None:
        self.inner = inner
        self.calls: Counter[str] = Counter()

    async def call(self, method, params=None, **kwargs):
        self.calls[method] += 1
        return await self.inner.call(method, params, **kwargs)


class _RenderReader:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.reads = 0

    async def read(self, object_path: str, object_hash: str, *, lane: str):
        self.reads += 1
        return read_render_object(self.root, object_path, expected_object_hash=object_hash)


class _Session:
    """One session, one source epoch, one render generation, appended to."""

    def __init__(self, object_root: Path, *, now: datetime) -> None:
        self.object_root = object_root
        self.now = now
        self.session_id = uuid4()
        self.source_epoch = uuid4()
        self.generation_id = uuid4()
        self.opaque_source_id = f"machine-agent/{self.source_epoch}.jsonl"
        self.position = 0

    def commit_params(self) -> dict[str, object]:
        position = self.position
        self.position += 1
        text = f"photon envelope {position} lattice"
        raw = seal_raw_object(
            self.object_root,
            RawObjectSpec(
                tenant_id="tenant-a",
                machine_id="cinder",
                session_id=self.session_id,
                provider="codex",
                opaque_source_id=self.opaque_source_id,
                source_epoch=self.source_epoch,
                range_kind="record_ordinal",
                range_start=position,
                range_end=position + 1,
                records=(RawRecord(source_position=position, data=text.encode()),),
            ),
        )
        render = seal_render_object(
            self.object_root,
            RenderObjectSpec(
                session_id=self.session_id,
                render_generation=self.generation_id,
                parser_revision="load-proof-v1",
                ordering_revision="semantic-order-v2",
                machine_id="cinder",
                provider="codex",
                opaque_source_id=self.opaque_source_id,
                source_epoch=self.source_epoch,
                source_envelope_id=raw.envelope_id,
                records=(
                    RenderRecord(
                        event_id=f"event-{raw.envelope_id[:16]}",
                        order_time_us=int(self.now.timestamp() * 1_000_000) + position,
                        source_position=position,
                        event_subordinal=0,
                        role="user" if position % 2 == 0 else "assistant",
                        content_text=text,
                        thread_id=None,
                        branch_kind="head",
                        raw_record_ordinal=0,
                    ),
                ),
            ),
        )
        return {
            "protocol_version": 2,
            "tenant_id": "tenant-a",
            "owner_id": "42",
            "session_id": str(self.session_id),
            "machine_id": "cinder",
            "provider": "codex",
            "opaque_source_id": self.opaque_source_id,
            "source_epoch": str(self.source_epoch),
            "predecessor_source_epoch": None,
            "epoch_opened_at": self.now.isoformat(),
            "range_kind": "record_ordinal",
            "range_start": position,
            "range_end": position + 1,
            "record_hashes": list(raw.record_hashes),
            "envelope_id": raw.envelope_id,
            "object_hash": raw.object_hash,
            "payload_hash": raw.payload_hash,
            "compressed_hash": raw.compressed_hash,
            "object_path": raw.object_path,
            "uncompressed_size": raw.uncompressed_size,
            "compressed_size": raw.compressed_size,
            "provenance_kind": "native",
            "render_state": "ready",
            "media_refs": [],
            "projectors": ["search-v2"],
            "render_manifest": {
                "generation_id": str(self.generation_id),
                "parser_revision": "load-proof-v1",
                "ordering_revision": "semantic-order-v2",
                "object_id": render.object_id,
                "object_hash": render.object_hash,
                "payload_hash": render.payload_hash,
                "object_path": render.object_path,
                "uncompressed_size": render.uncompressed_size,
                "compressed_size": render.compressed_size,
                "event_count": render.event_count,
                "first_order_key": render.first_order_key,
                "last_order_key": render.last_order_key,
                "user_messages": render.user_messages,
                "assistant_messages": render.assistant_messages,
                "tool_calls": render.tool_calls,
                "abandoned_events": render.abandoned_events,
                "first_user_message_preview": render.first_user_message_preview,
                "last_visible_text_preview": render.last_visible_text_preview,
            },
            "session_facts": {
                "environment": "production",
                "project": "longhouse",
                "cwd": "/workspace/longhouse",
                "git_repo": "cipher982/longhouse",
                "git_branch": "main",
                "started_at": self.now.isoformat(),
                "last_activity_at": (self.now + timedelta(microseconds=position)).isoformat(),
                "ended_at": None,
                "origin_kind": "shadow",
                "hidden_from_default_timeline": False,
                "launch_actor": None,
                "launch_surface": None,
            },
            "sealed_at": self.now.isoformat(),
        }


@asynccontextmanager
async def _daemons(*search_names: str):
    """A catalogd and the named searchds under one short socket root, all torn down."""

    # Unix socket paths are short; pytest's tmp_path is not.
    root = Path("/tmp") / f"lh-proj-load-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    try:
        async with AsyncExitStack() as stack:
            clients: dict[str, CatalogClient] = {}
            for name, daemon in [
                ("catalogd", CatalogDaemon(database_path=root / "live.db", socket_path=root / "catalogd.sock")),
                *((name, SearchDaemon(database_path=root / f"{name}.db", socket_path=root / f"{name}.sock")) for name in search_names),
            ]:
                await daemon.start()
                stack.push_async_callback(daemon.close)
                client = CatalogClient(root / f"{name}.sock", default_timeout_seconds=RPC_TIMEOUT_SECONDS)
                stack.push_async_callback(client.close)
                clients[name] = client
            yield root, clients
    finally:
        shutil.rmtree(root, ignore_errors=True)


def _search_state(path: Path, session_id: UUID) -> dict[str, object]:
    """Everything searchd serves for one session, minus clocks and row ids."""

    connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    connection.row_factory = sqlite3.Row
    key = str(session_id)
    try:
        index = dict(connection.execute("SELECT * FROM session_index WHERE session_id = ?", (key,)).fetchone())
        index.pop("published_at")
        events = sorted(
            tuple(row)
            for row in connection.execute(
                """
                SELECT event_key, generation_id, source_object_id, record_ordinal, event_id, order_time_us,
                       role, interaction_kind, title_eligible, provider, project, environment
                FROM events WHERE session_id = ?
                """,
                (key,),
            )
        )
        objects = sorted(
            tuple(row)
            for row in connection.execute(
                "SELECT object_id, generation_id, event_count, projection_hash FROM indexed_objects WHERE session_id = ?",
                (key,),
            )
        )
        membership = sorted(
            tuple(row)
            for row in connection.execute(
                "SELECT generation_id, desired_revision, object_id FROM projection_membership WHERE session_id = ?",
                (key,),
            )
        )
        searchable = sorted(
            tuple(row)
            for row in connection.execute(
                """
                SELECT s.event_id, s.source_object_id, s.order_time_us, s.role, s.indexed_through, s.event_count
                FROM searchable_events s WHERE s.session_id = ?
                """,
                (key,),
            )
        )
        return {"index": index, "events": events, "objects": objects, "membership": membership, "searchable": searchable}
    finally:
        connection.close()


@pytest.mark.asyncio
async def test_appending_one_object_to_a_large_session_costs_two_catalog_reads(tmp_path: Path):
    object_root = tmp_path / "objects-v2"
    now = datetime.now(UTC).replace(microsecond=0)
    session = _Session(object_root, now=now)
    async with _daemons("search", "fresh") as (root, clients):
        catalog, search, fresh = clients["catalogd"], clients["search"], clients["fresh"]
        for _ in range(BASE_OBJECTS):
            await catalog.call("storage.raw_object.commit.v2", session.commit_params())
        reader = _RenderReader(object_root)
        counted_catalog = _CountingClient(catalog)
        counted_search = _CountingClient(search)
        projector = SearchV2Projector(catalog=counted_catalog, search=counted_search, render_workers=reader, worker_id="load-proof")
        assert await projector.run_once(limit=1, now=now) == 1
        assert reader.reads == BASE_OBJECTS

        await catalog.call("storage.raw_object.commit.v2", session.commit_params())
        counted_catalog.calls.clear()
        counted_search.calls.clear()
        reader.reads = 0
        # A completed search-v2 pass settles (wall-clock completed_at) before the session is reclaimable.
        assert await projector.run_once(limit=1, now=datetime.now(UTC) + SEARCH_REPROJECT_SETTLE) == 1

        render_reads = {
            method: count for method, count in counted_catalog.calls.items() if method.startswith("storage.session.render_objects")
        }
        print(f"incremental pass: catalog={dict(counted_catalog.calls)} search={dict(counted_search.calls)} decodes={reader.reads}")
        # One id listing of the snapshot and one manifest read for the new
        # object. The manifest-paging projector made ceil(n / 100) reads, two
        # here.
        assert render_reads == {"storage.session.render_objects.ids.v2": 1, "storage.session.render_objects.read.v2": 1}
        assert counted_search.calls["search.index.objects.reuse.v2"] == 1
        assert counted_search.calls["search.index.object.v2"] == 1
        assert reader.reads == 1

        # The incremental result is exactly what a from-scratch projection of
        # the same revision builds.
        rebuild = SearchV2Projector(catalog=catalog, search=fresh, render_workers=_RenderReader(object_root), worker_id="rebuild")
        published = _search_state(root / "search.db", session.session_id)
        revision = str(published["index"]["desired_revision"])
        await rebuild._project(session_id=str(session.session_id), claimed_revision=int(revision))
        rebuilt = _search_state(root / "fresh.db", session.session_id)
        assert published["index"]["object_count"] == BASE_OBJECTS + 1
        assert published == rebuilt
        query = {
            "owner_id": "42",
            "query": f"envelope {BASE_OBJECTS}",
            "project": None,
            "provider": None,
            "environment": None,
            "window_start_us": None,
            "window_end_us": None,
            "limit": 10,
            "include_snippets": True,
            "include_origin_hidden": False,
        }
        assert [hit["session_id"] for hit in (await search.call("search.query.v2", query))["results"]] == [str(session.session_id)]


@pytest.mark.asyncio
async def test_render_object_id_listing_and_reads_stay_inside_the_frozen_snapshot(tmp_path: Path):
    now = datetime.now(UTC).replace(microsecond=0)
    session = _Session(tmp_path / "objects-v2", now=now)
    async with _daemons() as (_root, clients):
        catalog = clients["catalogd"]
        receipts = [await catalog.call("storage.raw_object.commit.v2", session.commit_params()) for _ in range(5)]
        frozen = int(str(receipts[2]["receipt"]["commit_seq"]))
        latest = int(str(receipts[4]["receipt"]["commit_seq"]))

        def ids_params(revision: int, after: str | None, limit: int) -> dict[str, object]:
            return {
                "session_id": str(session.session_id),
                "generation_id": None,
                "snapshot_revision": revision,
                "after_object_id": after,
                "limit": limit,
            }

        everything = await catalog.call("storage.session.render_objects.ids.v2", ids_params(latest, None, 100))
        assert everything["snapshot_object_count"] == 5 and everything["snapshot_event_count"] == 5
        assert everything["object_ids"] == sorted(everything["object_ids"]) and everything["has_more"] is False

        snapshot = await catalog.call("storage.session.render_objects.ids.v2", ids_params(frozen, None, 2))
        assert snapshot["snapshot_object_count"] == 3 and snapshot["has_more"] is True
        rest = await catalog.call("storage.session.render_objects.ids.v2", ids_params(frozen, snapshot["object_ids"][-1], 2))
        assert rest["has_more"] is False and len(rest["object_ids"]) == 1
        frozen_ids = snapshot["object_ids"] + rest["object_ids"]
        assert frozen_ids == sorted(frozen_ids) and set(frozen_ids) < set(everything["object_ids"])

        # A manifest read at the frozen revision returns only snapshot members:
        # an id admitted later is simply absent, which the projector treats as drift.
        later = sorted(set(everything["object_ids"]) - set(frozen_ids))
        read = await catalog.call(
            "storage.session.render_objects.read.v2",
            {
                "session_id": str(session.session_id),
                "generation_id": snapshot["generation_id"],
                "snapshot_revision": frozen,
                "object_ids": [frozen_ids[0], later[0]],
            },
        )
        assert [item["object_id"] for item in read["objects"]] == [frozen_ids[0]]
        assert read["objects"][0]["object_path"]
