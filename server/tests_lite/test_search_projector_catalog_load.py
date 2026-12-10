"""What one search projection costs the catalog, against real catalogd and searchd.

A session appended to for days re-projected every render object on every
revision: the projector paged full manifests 100 at a time, and each page
re-counted the whole snapshot. On dogfood a 14.7k-object session cost about 150
catalog reads per revision. These tests pin the cost of "one object appended to
a large session" and prove the incremental result is byte-for-byte the state a
from-scratch projection builds.
"""

from __future__ import annotations

import hashlib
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
    """Everything searchd serves for one session, minus clocks and row ids.

    Membership is compared as the published object set: an incremental store
    keeps each object's row from the revision that added it, where a fresh one
    adds every object at the current revision. Recent-lane rows are compared
    on every column a query reads; ``indexed_through``, ``event_count`` and
    ``source_commit_seq`` on those rows record the publication that wrote
    them and are not served (queries read them from ``session_index``).
    Archive ``events`` rows keep the scope (project, environment) they were
    indexed under, before and after incremental publication; queries read
    scope from ``session_index`` and the recent lane, so those columns are
    left out here.
    """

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
                       role, interaction_kind, title_eligible, provider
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
                """
                SELECT m.generation_id, m.object_id
                FROM projection_membership m JOIN session_index s ON s.session_id = m.session_id
                WHERE m.session_id = ? AND m.added_revision <= s.indexed_through
                  AND (m.removed_revision IS NULL OR m.removed_revision > s.indexed_through)
                """,
                (key,),
            )
        )
        lingering = connection.execute(
            """
            SELECT COUNT(*) FROM projection_membership m JOIN session_index s ON s.session_id = m.session_id
            WHERE m.session_id = ? AND (m.removed_revision <= s.indexed_through OR m.generation_id != s.generation_id)
            """,
            (key,),
        ).fetchone()[0]
        assert lingering == 0, "publication left departed memberships behind"
        searchable = sorted(
            tuple(row)
            for row in connection.execute(
                """
                SELECT s.event_id, s.source_object_id, s.record_ordinal, s.generation_id, s.order_time_us, s.role,
                       s.tool_name, s.interaction_kind, s.title_eligible, s.owner_id, s.project, s.provider,
                       s.environment, s.hidden_from_default_timeline, s.test_scope_visible,
                       s.user_hidden_from_timeline, s.tombstoned
                FROM searchable_events s WHERE s.session_id = ?
                """,
                (key,),
            )
        )
        fts_rows = connection.execute(
            "SELECT COUNT(*) FROM searchable_fts WHERE rowid IN (SELECT fast_key FROM searchable_events WHERE session_id = ?)",
            (key,),
        ).fetchone()[0]
        return {
            "index": index,
            "events": events,
            "objects": objects,
            "membership": membership,
            "searchable": searchable,
            "searchable_fts_rows": fts_rows,
        }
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
        assert counted_search.calls["search.index.objects.v2"] == 1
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


class _SnapshotCatalog:
    """A catalog that serves one session's render snapshot as the projector reads it.

    The incremental-versus-fresh cases below need edits catalogd cannot make on
    demand (an object replaced in place, objects dropped, a re-render), so the
    snapshot is a plain dict the test rewrites between revisions. Objects are
    real sealed render objects, read and hydrated the production way.
    """

    def __init__(self, object_root: Path, *, now: datetime) -> None:
        self.object_root = object_root
        self.now = now
        self.session_id = uuid4()
        self.generation_id = uuid4()
        self.source_epoch = uuid4()
        self.revision = 0
        self.objects: dict[str, dict[str, object]] = {}
        self.facts: dict[str, object] = {
            "owner_id": "42",
            "provider": "codex",
            "environment": "production",
            "project": "longhouse",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "device_id": "cinder",
            "started_at": now.isoformat(),
            "origin_kind": "shadow",
            "hidden_from_default_timeline": False,
            "user_hidden_from_timeline": False,
        }

    def seal(self, position: int, text: str, *, age: timedelta = timedelta(0)) -> str:
        base_us = int((self.now - age).timestamp() * 1_000_000) + position * 10
        records = (
            RenderRecord(
                event_id=f"user-{position}",
                order_time_us=base_us,
                source_position=position,
                event_subordinal=0,
                role="user",
                content_text=f"{text} question",
                branch_kind="head",
                raw_record_ordinal=0,
            ),
            RenderRecord(
                event_id=f"tool-{position}",
                order_time_us=base_us + 1,
                source_position=position,
                event_subordinal=1,
                role="assistant",
                tool_name="exec_command",
                tool_input_json={"cmd": f"grep {text}"},
                tool_output_text=f"{text} output",
                tool_call_id=f"call-{position}",
                branch_kind="head",
                raw_record_ordinal=1,
            ),
            RenderRecord(
                event_id=f"answer-{position}",
                order_time_us=base_us + 2,
                source_position=position,
                event_subordinal=2,
                role="assistant",
                content_text=f"{text} answer",
                branch_kind="head",
                raw_record_ordinal=2,
            ),
        )
        sealed = seal_render_object(
            self.object_root,
            RenderObjectSpec(
                session_id=self.session_id,
                render_generation=self.generation_id,
                parser_revision="equivalence-v1",
                ordering_revision="semantic-order-v2",
                machine_id="cinder",
                provider="codex",
                opaque_source_id="codex/equivalence.jsonl",
                source_epoch=self.source_epoch,
                source_envelope_id=hashlib.sha256(f"{self.generation_id}/{position}/{text}".encode()).hexdigest(),
                records=records,
            ),
        )
        self.objects[sealed.object_id] = {
            "object_id": sealed.object_id,
            "object_hash": sealed.object_hash,
            "object_path": sealed.object_path,
            "event_count": sealed.event_count,
            "position": position,
            "text": text,
            "age": age,
        }
        return sealed.object_id

    def rerender(self) -> None:
        """Move every object to a new render generation (new ids, same content)."""

        previous = list(self.objects.values())
        self.generation_id = uuid4()
        self.objects = {}
        for item in previous:
            self.seal(int(item["position"]), str(item["text"]), age=item["age"])

    def advance(self) -> int:
        self.revision += 1
        return self.revision

    async def call(self, method, params=None, **_kwargs):
        params = dict(params or {})
        session = {**self.facts, "commit_seq": self.revision}
        if method == "projector.store.bind.v2":
            return {"bound": True}
        if method == "projector.state.claim.v2":
            return {
                "claimed": [
                    {
                        "projector": "search-v2",
                        "session_id": str(self.session_id),
                        "claimed_revision": str(self.revision),
                        "failure_count": 0,
                    }
                ]
            }
        if method in {"projector.state.complete.v2", "projector.state.fail.v2"}:
            if method.endswith("fail.v2"):
                raise AssertionError(f"projection failed: {params}")
            return {"changed": True}
        ids = sorted(self.objects)
        common = {"found": True, "snapshot_revision": str(self.revision), "generation_id": str(self.generation_id)}
        if method == "storage.session.render_objects.ids.v2":
            after = params["after_object_id"]
            remaining = [object_id for object_id in ids if after is None or object_id > after]
            page = remaining[: params["limit"]]
            return {
                **common,
                "snapshot_object_count": len(ids),
                "snapshot_event_count": sum(int(item["event_count"]) for item in self.objects.values()),
                "session": session,
                "object_ids": page,
                "has_more": len(remaining) > len(page),
            }
        if method == "storage.session.render_objects.read.v2":
            return {**common, "objects": [self.objects[object_id] for object_id in params["object_ids"] if object_id in self.objects]}
        raise AssertionError(f"unexpected catalog call {method}")


@asynccontextmanager
async def _search_daemons(root: Path, *names: str):
    async with AsyncExitStack() as stack:
        clients: dict[str, CatalogClient] = {}
        for name in names:
            daemon = SearchDaemon(database_path=root / f"{name}.db", socket_path=root / f"{name}.sock")
            await daemon.start()
            stack.push_async_callback(daemon.close)
            client = CatalogClient(root / f"{name}.sock", default_timeout_seconds=RPC_TIMEOUT_SECONDS)
            stack.push_async_callback(client.close)
            clients[name] = client
        yield clients


def _query(text: str, **overrides: object) -> dict[str, object]:
    return {
        "owner_id": "42",
        "query": text,
        "project": None,
        "provider": None,
        "environment": None,
        "window_start_us": None,
        "window_end_us": None,
        "limit": 10,
        "include_snippets": True,
        "include_origin_hidden": False,
        **overrides,
    }


async def _served(client: CatalogClient, queries: list[dict[str, object]]) -> list[list[tuple[object, ...]]]:
    served = []
    for query in queries:
        response = await client.call("search.query.v2", query)
        expected_scope = "published_recent" if query["window_start_us"] is not None else "published_archive"
        assert response["search_scope"] == expected_scope
        results = response["results"]
        served.append(
            [
                (hit["session_id"], hit["source_object_id"], hit["record_ordinal"], hit.get("content_snippet"), hit.get("project"))
                for hit in results
            ]
        )
    return served


@pytest.mark.asyncio
async def test_incremental_projection_matches_a_fresh_projection_through_appends_edits_and_removals(tmp_path, monkeypatch):
    """Every pass writes only what changed, and serves exactly what a from-scratch projection serves.

    Steps: build, append, replace one object in place, drop objects from the
    middle of the id range, change scope and visibility, re-render into a new
    generation. Small reuse batches put the edits inside, between and at the
    ends of the id ranges searchd checks for departed objects.
    """

    import zerg.services.search_v2_projector as projector_module

    monkeypatch.setattr(projector_module, "REUSE_BATCH_SIZE", 7)
    object_root = tmp_path / "objects-v2"
    monkeypatch.setenv("LONGHOUSE_STORAGE_V2_ROOT", str(object_root))
    now = datetime.now(UTC).replace(microsecond=0)
    catalog = _SnapshotCatalog(object_root, now=now)
    for position in range(30):
        catalog.seal(position, f"quasar{position}", age=timedelta(days=120) if position < 3 else timedelta(0))
    lexical = [
        _query("quasar7"),
        _query("quasar7 answer"),
        _query("grep"),
        _query("output"),
        _query("nebula"),
        _query("quasar12"),
        _query("quasar1"),
        _query("question", project="longhouse"),
        _query("question", project="renamed"),
    ]
    # No window searches the archive lane; a window inside the recent horizon
    # searches the recent lane, which is the one publication now edits in place.
    recent_start_us = int((now - timedelta(days=30)).timestamp() * 1_000_000)
    queries = [*lexical, *({**query, "window_start_us": recent_start_us} for query in lexical)]

    root = Path("/tmp") / f"lh-proj-eq-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    try:
        async with _search_daemons(root, "search") as clients:
            projector = SearchV2Projector(
                catalog=catalog, search=clients["search"], render_workers=_RenderReader(object_root), worker_id="incremental"
            )

            async def pass_and_compare(step: str) -> dict[str, object]:
                revision = catalog.advance()
                assert await projector.run_once(limit=1, now=now) == 1
                fresh_root = root / f"fresh-{revision}"
                fresh_root.mkdir()
                async with _search_daemons(fresh_root, "fresh") as fresh:
                    rebuild = SearchV2Projector(
                        catalog=catalog, search=fresh["fresh"], render_workers=_RenderReader(object_root), worker_id="rebuild"
                    )
                    await rebuild._project(session_id=str(catalog.session_id), claimed_revision=revision)
                    incremental = _search_state(root / "search.db", catalog.session_id)
                    rebuilt = _search_state(fresh_root / "fresh.db", catalog.session_id)
                    assert incremental == rebuilt, step
                    assert await _served(clients["search"], queries) == await _served(fresh["fresh"], queries), step
                return incremental

            built = await pass_and_compare("build")
            assert built["index"]["object_count"] == 30
            # Objects older than the recent window stay out of the recent lane.
            assert len(built["searchable"]) == 27 * 3

            catalog.seal(30, "nebula appended")
            appended = await pass_and_compare("append")
            assert appended["index"]["object_count"] == 31

            replaced = next(object_id for object_id, item in catalog.objects.items() if item["position"] == 7)
            del catalog.objects[replaced]
            catalog.seal(7, "quasar7 edited")
            edited = await pass_and_compare("replace one object")
            assert replaced not in {object_id for _generation, object_id in edited["membership"]}

            ordered = sorted(catalog.objects)
            for object_id in (ordered[0], ordered[8], ordered[13], ordered[14], ordered[-1]):
                del catalog.objects[object_id]
            removed = await pass_and_compare("remove objects")
            assert removed["index"]["object_count"] == 26

            catalog.facts.update(project="renamed", user_hidden_from_timeline=False, hidden_from_default_timeline=False)
            await pass_and_compare("rename project")

            catalog.facts.update(user_hidden_from_timeline=True)
            hidden = await pass_and_compare("hide session")
            assert hidden["searchable"] and all(row[-2] == 1 for row in hidden["searchable"])

            catalog.facts.update(user_hidden_from_timeline=False)
            catalog.rerender()
            await pass_and_compare("new render generation")

            catalog.objects.clear()
            emptied = await pass_and_compare("every object gone")
            assert emptied["membership"] == [] and emptied["events"] == [] and emptied["searchable"] == []
    finally:
        shutil.rmtree(root, ignore_errors=True)


def _wal_frames(database: Path) -> int:
    wal = Path(f"{database}-wal")
    if not wal.exists():
        return 0
    # 32-byte WAL header, then one 24-byte frame header per 4 KiB page.
    return max(0, wal.stat().st_size - 32) // (24 + 4096)


@pytest.mark.asyncio
async def test_an_append_pass_writes_wal_in_proportion_to_the_new_object(tmp_path, monkeypatch):
    """Appending one object to a 1,000-object session must not rewrite the session.

    Before 2026-12-05 every pass copied each object's membership row to the
    new revision, deleted the old copies through a random-key index, and
    deleted and reinserted the session's whole recent lane and its full-text
    rows. On this shape that was 611 WAL frames for a pass with nothing new
    and 683 (2.8 MB) for a one-object append; on david010 a 1,366-object
    session cost about 5.5 MB per pass. Now an unchanged pass writes 2 frames
    and the append 44: the new object's rows plus a few bookkeeping pages.
    """

    object_root = tmp_path / "objects-v2"
    monkeypatch.setenv("LONGHOUSE_STORAGE_V2_ROOT", str(object_root))
    now = datetime.now(UTC).replace(microsecond=0)
    catalog = _SnapshotCatalog(object_root, now=now)
    for position in range(1_000):
        catalog.seal(position, f"pulsar{position}")
    root = Path("/tmp") / f"lh-proj-wal-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    database = root / "search.db"
    try:
        daemon = SearchDaemon(database_path=database, socket_path=root / "search.sock")
        await daemon.start()
        client = CatalogClient(root / "search.sock", default_timeout_seconds=RPC_TIMEOUT_SECONDS)
        try:
            writer = daemon._store.connection
            # Keep every frame of a pass in the log so the file size counts them.
            writer.execute("PRAGMA wal_autocheckpoint=0")
            projector = SearchV2Projector(catalog=catalog, search=client, render_workers=_RenderReader(object_root), worker_id="wal")

            async def pass_frames() -> int:
                writer.execute("PRAGMA wal_checkpoint(TRUNCATE)")
                catalog.advance()
                assert await projector.run_once(limit=1, now=now) == 1
                return _wal_frames(database)

            build = await pass_frames()
            unchanged = await pass_frames()
            catalog.seal(1_000, "pulsar appended")
            appended = await pass_frames()
            print(f"WAL frames: build={build} unchanged={unchanged} append_one_object={appended}")
            # Nothing new: session_index and its owner index, nothing else.
            assert unchanged <= 4
            # One 3-record object: its events, indexes and FTS rows, both lanes.
            assert appended <= 100
            assert appended * 50 < build
            recent = int((now - timedelta(days=1)).timestamp() * 1_000_000)
            assert (await client.call("search.query.v2", _query("pulsar appended", window_start_us=recent)))["results"]
        finally:
            await client.close()
            await daemon.close()
    finally:
        shutil.rmtree(root, ignore_errors=True)
