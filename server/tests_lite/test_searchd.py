from __future__ import annotations

import asyncio
import base64
import hashlib
import sqlite3
import sys
import threading
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import NAMESPACE_URL
from uuid import UUID
from uuid import uuid4
from uuid import uuid5

import numpy as np
import pytest

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.embedding_space import ACTIVE_EMBEDDING_DIMS
from zerg.embedding_space import ACTIVE_EMBEDDING_MODEL
from zerg.searchd.hydration import HydrationResult
from zerg.searchd.hydration import RenderHydrator
from zerg.searchd.server import SearchDaemon
from zerg.searchd.server import _embedding_write_params
from zerg.searchd.store import _CANDIDATE_CEILING
from zerg.searchd.store import _CONTEXT_AFTER_SQL
from zerg.searchd.store import _CONTEXT_BEFORE_SQL
from zerg.searchd.store import _CONTEXT_TARGET_BY_POSITION_SQL
from zerg.searchd.store import _CONTEXT_TARGET_SQL
from zerg.searchd.store import _EVENT_COUNTS_SQL
from zerg.searchd.store import _SEARCH_SQL
from zerg.searchd.store import _SESSION_OBJECT_COUNTS_SQL
from zerg.searchd.store import SCHEMA_GENERATION
from zerg.searchd.store import SearchStore
from zerg.searchd.store import _bounded_recall_context
from zerg.searchd.store import _bounded_worklog_content
from zerg.searchd.store import _fts_query
from zerg.searchd.store import _query_excerpt
from zerg.searchd.store import object_set_hash
from zerg.searchd.store import open_search_database
from zerg.storage_v2.render_objects import DecodedRenderObject
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.render_objects import seal_render_object


def test_recall_context_per_turn_budget_and_truncation_are_explicit():
    rows = [
        {"search_event_id": 1, "content_text": "a" * 200, "event_id": "first"},
        {"search_event_id": 2, "content_text": "é" * 200, "event_id": "second"},
    ]

    bounded, truncated, anchor_seen = _bounded_recall_context(rows, max_content_bytes=160, anchor_event_id=1)

    assert truncated is True
    assert anchor_seen is True
    assert all(len(row["content_text"].encode("utf-8")) <= 160 for row in bounded)
    assert all(row["content_text_truncated"] is True for row in bounded)
    assert [row["content_text_full_bytes"] for row in bounded] == [200, 400]


def test_recall_context_applies_the_same_predictable_cap_to_every_turn():
    rows = [{"search_event_id": event_id, "content_text": str(event_id) * 1_000} for event_id in range(1, 6)]

    bounded, truncated, anchor_seen = _bounded_recall_context(rows, max_content_bytes=819, anchor_event_id=3)

    assert truncated is True
    assert anchor_seen is True
    assert all(len(row["content_text"].encode("utf-8")) <= 819 for row in bounded)


def test_hydration_batches_cache_hits_and_reports_a_decoded_byte_budget(monkeypatch, tmp_path):
    digest = "a" * 64
    spec = RenderObjectSpec(
        session_id=uuid4(),
        render_generation=uuid4(),
        parser_revision="test",
        ordering_revision="test",
        machine_id="cinder",
        provider="codex",
        opaque_source_id="session.jsonl",
        source_epoch=uuid4(),
        source_envelope_id="b" * 64,
        records=(
            RenderRecord("one", 1, 1, 0, "user", content_text="first"),
            RenderRecord("two", 2, 2, 0, "assistant", content_text="second"),
        ),
    )
    reads = 0

    def read(*_args, **_kwargs):
        nonlocal reads
        reads += 1
        return DecodedRenderObject(spec=spec, object_hash=digest, payload_hash="c" * 64)

    monkeypatch.setattr("zerg.searchd.hydration.read_render_object", read)
    hydrator = RenderHydrator(root=tmp_path)
    rows = [{"source_object_id": digest, "record_ordinal": 0}, {"source_object_id": digest, "record_ordinal": 1}]

    first = hydrator.hydrate(rows, byte_budget=64)
    second = hydrator.hydrate(rows, byte_budget=64)
    bounded = hydrator.hydrate(rows, byte_budget=4)

    assert [row["content_text"] for row in first.rows] == ["first", "second"]
    assert first.complete is True
    assert [row["content_text"] for row in second.rows] == ["first", "second"]
    assert reads == 1
    assert [row["content_text"] for row in bounded.rows] == ["first"]
    assert bounded.complete is False


def test_hydration_caps_each_turn_before_charging_and_keeps_a_typed_gap(monkeypatch, tmp_path):
    digest = "d" * 64
    spec = RenderObjectSpec(
        session_id=uuid4(),
        render_generation=uuid4(),
        parser_revision="test",
        ordering_revision="test",
        machine_id="cinder",
        provider="codex",
        opaque_source_id="session.jsonl",
        source_epoch=uuid4(),
        source_envelope_id="e" * 64,
        records=(RenderRecord("one", 1, 1, 0, "user", content_text="é" * 100),),
    )

    def read(*_args, **_kwargs):
        return DecodedRenderObject(spec=spec, object_hash=digest, payload_hash="f" * 64)

    monkeypatch.setattr("zerg.searchd.hydration.read_render_object", read)
    hydrated = RenderHydrator(root=tmp_path).hydrate(
        [
            {"search_event_id": 1, "source_object_id": digest, "record_ordinal": 0},
            {"search_event_id": 2, "source_object_id": digest, "record_ordinal": 1},
        ],
        byte_budget=32,
        per_row_byte_cap=32,
    )

    assert len(hydrated.rows[0]["content_text"].encode()) <= 32
    assert hydrated.rows[1]["hydration_gap"] == "render_object_unavailable"
    assert hydrated.complete is False


def test_query_excerpt_matches_non_adjacent_and_diacritic_folded_tokens():
    accented = "caf" + chr(0xE9)
    excerpt = _query_excerpt(f"before {accented} middle separate later", "cafe later")

    assert excerpt is not None
    assert accented in excerpt
    assert "later" in excerpt


def test_query_excerpt_keeps_original_punctuation():
    excerpt = _query_excerpt("Find krypton-needle in\n  src/app.py:12 now", "krypton-needle")

    assert excerpt == "Find krypton-needle in src/app.py:12 now"


def _records(text: str) -> list[dict]:
    return [
        {
            "event_id": "event-1",
            "record_ordinal": 0,
            "order_time_us": 1_720_780_400_000_000,
            "source_position": 10,
            "event_subordinal": 0,
            "role": "user",
            "interaction_kind": "durable_user_message",
            "content_text": text,
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": "thread-subagent",
            "branch_kind": "subagent",
        },
        {
            "event_id": "event-2",
            "record_ordinal": 1,
            "order_time_us": 1_720_780_400_000_001,
            "source_position": 11,
            "event_subordinal": 0,
            "role": "assistant",
            "interaction_kind": "provider_system",
            "content_text": "indexed answer",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": "thread-subagent",
            "branch_kind": "subagent",
        },
    ]


@pytest.fixture(autouse=True)
def _seal_search_render_objects(tmp_path, monkeypatch):
    """Make legacy index-object fixtures exercise the real render-object contract."""

    monkeypatch.setenv("LONGHOUSE_STORAGE_V2_ROOT", str(tmp_path / "objects-v2"))
    aliases: dict[str, str] = {}
    original_index_object = SearchStore.index_object
    original_object_set_hash = object_set_hash

    def index_object(store, **kwargs):
        alias = kwargs["object_id"]
        object_id = aliases.get(alias)
        if object_id is None:
            records = kwargs["records"]
            spec = RenderObjectSpec(
                session_id=UUID(kwargs["session_id"]),
                render_generation=UUID(kwargs["generation_id"]),
                parser_revision="test",
                ordering_revision="test",
                machine_id=kwargs["machine_id"],
                provider=kwargs["provider"],
                opaque_source_id=kwargs["opaque_source_id"],
                source_epoch=UUID(kwargs["source_epoch"]),
                source_envelope_id=hashlib.sha256(b"test-source-envelope").hexdigest(),
                records=tuple(
                    RenderRecord(
                        event_id=record["event_id"],
                        order_time_us=record["order_time_us"],
                        source_position=record["source_position"],
                        event_subordinal=record["event_subordinal"],
                        role=record["role"],
                        content_text=record.get("content_text"),
                        tool_name=record.get("tool_name"),
                        tool_output_text=record.get("tool_output_text"),
                        tool_call_id=record.get("tool_call_id"),
                        thread_id=record.get("thread_id"),
                        branch_kind=record.get("branch_kind"),
                        raw_record_ordinal=record["record_ordinal"],
                        # Searchd receives the original semantic fact. The
                        # fixture seal only needs the text-bearing object.
                        interaction_kind=None,
                    )
                    for record in records
                ),
            )
            object_id = seal_render_object(tmp_path / "objects-v2", spec).object_id
            aliases[alias] = object_id
        return original_index_object(store, **{**kwargs, "object_id": object_id})

    def mapped_object_set_hash(object_ids):
        return original_object_set_hash([aliases.get(object_id, object_id) for object_id in object_ids])

    monkeypatch.setattr(SearchStore, "index_object", index_object)
    monkeypatch.setattr(sys.modules[__name__], "object_set_hash", mapped_object_set_hash)


async def _start_with_resident_index(daemon: SearchDaemon) -> None:
    """Start searchd and wait for its first resident vector load, which runs after the socket is up."""

    await daemon.start()
    assert daemon._dense_index is not None
    for _ in range(500):
        if daemon._dense_index.ready and daemon._dense_refresh_task is None:
            return
        await asyncio.sleep(0.01)
    raise AssertionError("searchd did not load its resident vectors")


def _search_params(query: str) -> dict:
    return {
        "owner_id": "42",
        "query": query,
        "project": None,
        "provider": None,
        "environment": None,
        "window_start_us": None,
        "window_end_us": None,
        "limit": 10,
        "include_snippets": True,
        "include_origin_hidden": False,
    }


def _publish_visibility_fixture(
    store: SearchStore,
    *,
    session_id: str,
    environment: str,
    hidden: bool,
    test_scope_visible: bool,
    order_time_us: int,
    source_commit_seq: int = 0,
    owner_id: str = "42",
    device_id: str | None = None,
    text: str = "scope needle",
) -> None:
    generation_id = str(uuid4())
    object_id = str(uuid4())
    source_epoch = str(uuid4())
    records = [{**record, "order_time_us": order_time_us + index} for index, record in enumerate(_records(text))]
    assert (
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="codex",
            machine_id="cinder",
            project="longhouse",
            environment=environment,
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            opaque_source_id=f"codex/{session_id}.jsonl",
            source_epoch=source_epoch,
            records=records,
        )["created"]
        is True
    )
    assert (
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id=owner_id,
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=len(records),
            project="longhouse",
            provider="codex",
            environment=environment,
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.fromtimestamp(order_time_us / 1_000_000, UTC).isoformat(),
            device_id=device_id,
            hidden_from_default_timeline=hidden,
            test_scope_visible=test_scope_visible,
            source_commit_seq=source_commit_seq,
        )["published"]
        is True
    )


def test_lexical_device_scope_filters_before_top_k_and_keeps_owner_isolation(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    target_id = str(uuid4())
    other_device_id = str(uuid4())
    other_owner_id = str(uuid4())
    try:
        _publish_visibility_fixture(
            store,
            session_id=target_id,
            environment="local",
            hidden=False,
            test_scope_visible=False,
            order_time_us=1_720_780_400_000_000,
            device_id="cinder",
        )
        _publish_visibility_fixture(
            store,
            session_id=other_device_id,
            environment="local",
            hidden=False,
            test_scope_visible=False,
            order_time_us=1_720_780_400_000_100,
            device_id="olive",
        )
        _publish_visibility_fixture(
            store,
            session_id=other_owner_id,
            environment="local",
            hidden=False,
            test_scope_visible=False,
            order_time_us=1_720_780_400_000_200,
            owner_id="99",
            device_id="cinder",
        )

        params = _search_params("scope needle")
        params.update(device_id="cinder", limit=1, include_snippets=False)
        scoped = store.search(**params)
        assert [row["session_id"] for row in scoped["results"]] == [target_id]
        assert scoped["results"][0]["device_id"] == "cinder"

        other_owner_params = {**params, "owner_id": "99"}
        assert [row["session_id"] for row in store.search(**other_owner_params)["results"]] == [other_owner_id]
    finally:
        connection.close()


def test_old_lexical_rows_fall_back_to_retained_machine_identity(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    try:
        _publish_visibility_fixture(
            store,
            session_id=session_id,
            environment="local",
            hidden=False,
            test_scope_visible=False,
            order_time_us=1_720_780_400_000_000,
        )
        params = _search_params("scope needle")
        params.update(device_id="cinder", include_snippets=False)
        result = store.search(**params)
        assert [row["session_id"] for row in result["results"]] == [session_id]
        assert result["results"][0]["device_id"] == "cinder"
    finally:
        connection.close()


def test_include_test_reveals_only_test_environment_hidden_rows_in_search_and_worklog(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    ordinary_id = str(uuid4())
    automation_id = str(uuid4())
    try:
        _publish_visibility_fixture(
            store,
            session_id=ordinary_id,
            environment="test",
            hidden=True,
            test_scope_visible=True,
            order_time_us=now_us,
        )
        _publish_visibility_fixture(
            store,
            session_id=automation_id,
            environment="test",
            hidden=True,
            test_scope_visible=False,
            order_time_us=now_us + 10,
        )
        hidden = store.search(**_search_params("scope needle"), include_test=False)
        included = store.search(**_search_params("scope needle"), include_test=True)
        assert hidden["results"] == []
        assert {row["session_id"] for row in included["results"]} == {ordinary_id}

        worklog = store._worklog_sessions(
            owner_id="42",
            window_start_us=now_us - 1,
            window_end_us=now_us + 100,
            include_test=True,
            cursor=None,
            limit=10,
        )
        assert [row["session_id"] for row in worklog["items"]] == [ordinary_id]
    finally:
        connection.close()


def test_e2e_reset_clears_the_entire_derived_search_corpus(tmp_path, monkeypatch):
    monkeypatch.setenv("ENVIRONMENT", "test:e2e")
    monkeypatch.setenv("TESTING", "1")
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    try:
        _publish_visibility_fixture(
            store,
            session_id=str(uuid4()),
            environment="test:e2e",
            hidden=False,
            test_scope_visible=False,
            order_time_us=int(datetime.now(UTC).timestamp() * 1_000_000),
        )
        assert store.ping()["published_sessions"] == 1

        reset = store.reset_e2e_user_data()

        assert reset["reset"] is True
        assert store.ping()["published_sessions"] == 0
        assert store.search(**_search_params("needle"))["results"] == []
        assert connection.execute("SELECT COUNT(*) FROM events_fts").fetchone()[0] == 0
    finally:
        connection.close()


@pytest.mark.asyncio
async def test_searchd_does_not_register_e2e_reset_without_both_test_flags(tmp_path, monkeypatch):
    monkeypatch.setenv("ENVIRONMENT", "test:e2e")
    monkeypatch.delenv("TESTING", raising=False)
    socket_parent = Path("/tmp") / f"lhs-reset-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await _start_with_resident_index(daemon)
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("test.user_data.reset.v2")
        assert exc_info.value.code == "unknown_method"
    finally:
        await client.close()
        await daemon.close()
        socket_parent.rmdir()


def test_worklog_export_bounds_oversized_messages_without_splitting_utf8():
    content = "a" * (128 * 1024) + "💾"

    bounded = _bounded_worklog_content(content)

    assert len(bounded.encode("utf-8")) <= 128 * 1024
    assert bounded.endswith("[Longhouse worklog export truncated oversized message]")
    assert "�" not in bounded


def test_worklog_export_preserves_messages_within_the_boundary():
    assert _bounded_worklog_content("ordinary message") == "ordinary message"


def test_recall_context_drops_tool_output_and_reports_pre_cap_truncation(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"recall-truncation").hexdigest()
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    records = [{**_records("unused")[0], "order_time_us": now_us, "content_text": "é" * 100, "tool_output_text": "hidden output"}]
    try:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="codex",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd=None,
            git_repo=None,
            opaque_source_id="recall.jsonl",
            source_epoch=str(uuid4()),
            records=records,
        )
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=1,
            project="longhouse",
            provider="codex",
            environment="local",
            cwd=None,
            git_repo=None,
            started_at=datetime.now(UTC).isoformat(),
        )
        event_id = connection.execute("SELECT key FROM events").fetchone()[0]
        result = store.recall_context(
            owner_id="42",
            session_id=session_id,
            generation_id=generation_id,
            search_event_id=event_id,
            before_turns=0,
            after_turns=0,
            max_content_bytes=40,
        )
        turn = result["context"][0]
        assert result["evidence_status"] == "partial"
        assert turn["content_text_truncated"] is True
        assert turn["content_text_full_bytes"] == 200
        assert turn["content_text"].endswith(" …[truncated]")
        assert "tool_output_text" not in turn
    finally:
        connection.close()


def test_worklog_day_skips_bad_rows_and_exports_oversized_turns(tmp_path, monkeypatch):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"worklog-gaps").hexdigest()
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    records = [
        {
            **_records("unused")[0],
            "event_id": f"null-{index}",
            "record_ordinal": index,
            "order_time_us": now_us + index,
            "content_text": None,
        }
        for index in range(500)
    ] + [
        {
            **_records("unused")[1],
            "event_id": "oversized",
            "record_ordinal": 500,
            "order_time_us": now_us + 500,
            "content_text": "e" * (2 * 128 * 1024),
        },
        {
            **_records("unused")[0],
            "event_id": "after-gap",
            "record_ordinal": 501,
            "order_time_us": now_us + 501,
            "content_text": "after gap",
        },
    ]
    try:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="codex",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd=None,
            git_repo=None,
            opaque_source_id="worklog.jsonl",
            source_epoch=str(uuid4()),
            records=records,
        )
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=len(records),
            project="longhouse",
            provider="codex",
            environment="local",
            cwd=None,
            git_repo=None,
            started_at=datetime.now(UTC).isoformat(),
        )
        page = store.worklog_day(
            owner_id="42",
            window_start_us=now_us - 1,
            window_end_us=now_us + 1_000,
            include_test=False,
            section="events",
            snapshot_id=None,
            offset=0,
            limit=10,
        )
        assert [item["content_text"] for item in store._worklog_snapshots[page["snapshot_id"]].events] == [
            _bounded_worklog_content(records[500]["content_text"]),
            "after gap",
        ]

        original_hydrate = store._hydrator.hydrate

        def hydrate_with_mid_page_gap(rows, **_kwargs):
            if not rows:
                return HydrationResult(rows=[], complete=True)
            hydrated = []
            for row in rows:
                ordinal = int(row["record_ordinal"])
                if ordinal == 500:
                    hydrated.append({**row, "content_text": None, "tool_output_text": None, "hydration_gap": "missing"})
                else:
                    hydrated.append({**row, "content_text": records[ordinal]["content_text"], "tool_output_text": None})
            return HydrationResult(rows=hydrated, complete=False)

        monkeypatch.setattr(store._hydrator, "hydrate", hydrate_with_mid_page_gap)
        store._worklog_snapshots.clear()
        gap_page = store.worklog_day(
            owner_id="42",
            window_start_us=now_us - 1,
            window_end_us=now_us + 1_000,
            include_test=False,
            section="events",
            snapshot_id=None,
            offset=0,
            limit=10,
        )
        assert [item["content_text"] for item in store._worklog_snapshots[gap_page["snapshot_id"]].events] == ["after gap"]
        monkeypatch.setattr(store._hydrator, "hydrate", original_hydrate)
    finally:
        connection.close()


def test_embedding_write_contract_accepts_full_desired_episode_set():
    vector = np.zeros(ACTIVE_EMBEDDING_DIMS, dtype=np.float32)
    vector[0] = 1.0
    params = _embedding_write_params(
        {
            "session_id": str(uuid4()),
            "owner_id": "owner-1",
            "generation_id": str(uuid4()),
            "revision": "3",
            "model": ACTIVE_EMBEDDING_MODEL,
            "dims": ACTIVE_EMBEDDING_DIMS,
            "complete": True,
            "desired_episode_ordinals": [0, 1, 2],
            "reused_episodes": [],
            "episodes": [
                {
                    "episode_ordinal": 2,
                    "event_index_start": 4,
                    "event_index_end": 5,
                    "start_order_time_us": 123,
                    "content_hash": "c" * 64,
                    "embedding": base64.b64encode(vector.tobytes()).decode("ascii"),
                }
            ],
        }
    )

    assert params["desired_episode_ordinals"] == [0, 1, 2]


@pytest.mark.parametrize("ordinals", [[0, 0], [-1], [True]])
def test_embedding_write_contract_rejects_invalid_desired_episode_set(ordinals):
    with pytest.raises(ValueError, match="desired embedding episode ordinals"):
        _embedding_write_params(
            {
                "session_id": str(uuid4()),
                "owner_id": "owner-1",
                "generation_id": str(uuid4()),
                "revision": "3",
                "model": ACTIVE_EMBEDDING_MODEL,
                "dims": ACTIVE_EMBEDDING_DIMS,
                "complete": True,
                "desired_episode_ordinals": ordinals,
                "reused_episodes": [],
                "episodes": [],
            }
        )


@pytest.mark.parametrize(
    ("raw", "expected"),
    [
        ("search.db", '"search db"'),
        ("--no-verify", '"no verify"'),
        ("server/zerg/searchd/store.py", '"server zerg searchd store py"'),
        ('"exact closing text"', '"exact closing text"'),
        ("repair session recall", '"repair" "session" "recall"'),
        ("50068012e", '"50068012e"'),
        ("NOT NULL", '"NOT" "NULL"'),
        ("NEAR", '"NEAR"'),
        ("---", ""),
    ],
)
def test_fts_query_preserves_compact_identifiers_as_phrases(raw, expected):
    assert _fts_query(raw) == expected


def _index_text(store: SearchStore, *, session_id: str, text: str) -> None:
    _publish_visibility_fixture(
        store,
        session_id=session_id,
        environment="production",
        hidden=False,
        test_scope_visible=False,
        order_time_us=int(datetime.now(UTC).timestamp() * 1_000_000),
        text=text,
    )


@pytest.mark.parametrize("query", ["NOT NULL", "add column NOT NULL", "OR", "ALTER TABLE ADD NOT NULL"])
def test_uppercase_boolean_words_are_searched_as_words(tmp_path, query):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    try:
        _index_text(store, session_id=session_id, text="ALTER TABLE users ADD column email NOT NULL OR fail")
        result = store.search(**_search_params(query))
        assert [row["session_id"] for row in result["results"]] == [session_id]
    finally:
        connection.close()


def _fuzz_queries(count: int) -> list[str]:
    import random

    rng = random.Random(20261207)
    pieces = [
        "AND",
        "OR",
        "NOT",
        "NEAR",
        "NEAR(",
        "near",
        "*",
        "^",
        '"',
        "'",
        "(",
        ")",
        "{",
        "}",
        ":",
        "+",
        "-",
        ",",
        ".",
        "/",
        "\\",
        "NULL",
        "column",
        "a",
        "é",
        "日本",
        "\x00",
        "\t",
        "\n",
        "%",
        "_",
        "?",
        "!",
        "=",
        "<",
        ">",
        "|",
        "&",
        ";",
        "`",
        "~",
        "[",
        "]",
        "$",
        "#",
        "@",
        "col:",
        "-col",
        "{a b}:",
        "NEAR(a b, 3)",
    ]
    queries = ["", " ", '"', '""', "AND", "OR OR", "NOT NOT", "NEAR(", "*", "^a", "a*", "(", ")", "a:b", "-a"]
    while len(queries) < count:
        queries.append((rng.choice(["", " "])).join(rng.choice(pieces) for _ in range(rng.randint(1, 8))))
    return queries


def test_no_search_input_reaches_fts5_as_syntax(tmp_path):
    """Any input either matches or misses; none is an FTS5 syntax error.

    The route maps every searchd error to a 503 "derived search index is
    unavailable", so a user query must never raise here.
    """

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    try:
        _index_text(store, session_id=str(uuid4()), text="ALTER TABLE users ADD column email NOT NULL OR fail")
        for query in _fuzz_queries(400):
            result = store.search(**_search_params(query))
            assert isinstance(result["results"], list), query
    finally:
        connection.close()


def test_search_preserves_every_natural_query_term(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    try:
        assert connection.execute("SELECT 1 FROM sqlite_master WHERE name = 'events_fts_vocab'").fetchone() is None
        query, token_count, compiled_token_count = SearchStore(connection)._compile_fts_query("please explain managed session recovery")
        assert query == '"please" "explain" "managed" "session" "recovery"'
        assert (token_count, compiled_token_count) == (5, 5)
    finally:
        connection.close()


def test_searchd_rebuilds_an_incompatible_disposable_store(tmp_path):
    path = tmp_path / "search.db"
    connection = open_search_database(path)
    previous_store_id = connection.execute("SELECT store_id FROM search_meta").fetchone()[0]
    connection.execute("UPDATE search_meta SET schema_generation = 'obsolete'")
    connection.close()

    rebuilt = open_search_database(path)
    try:
        meta = rebuilt.execute("SELECT schema_version, schema_generation FROM search_meta").fetchone()
        assert tuple(meta) == (1, SCHEMA_GENERATION)
        assert rebuilt.execute("SELECT store_id FROM search_meta").fetchone()[0] != previous_store_id
        assert rebuilt.execute("SELECT COUNT(*) FROM sessions").fetchone()[0] == 0
    finally:
        rebuilt.close()


def _insert_embedding(connection, *, locator):
    connection.execute(
        """
        INSERT INTO episode_embeddings(
            session_id, owner_id, generation_id, revision, episode_ordinal, event_index_start, event_index_end,
            start_order_time_us, model, dims, content_hash, embedding, updated_at
        ) VALUES ('s', '42', 'g', 1, ?, 0, 1, ?, 'm', 2, ?, X'0000803F00000000', '2026-08-01T00:00:00+00:00')
        """,
        (0 if locator else 1, 1_000 if locator else None, "h0" if locator else "h1"),
    )


def test_schema_change_carries_embeddings_into_the_rebuilt_store(tmp_path):
    """A generation bump must not recompute every vector in the corpus."""

    path = tmp_path / "search.db"
    connection = open_search_database(path)
    _insert_embedding(connection, locator=True)
    _insert_embedding(connection, locator=False)
    connection.execute(
        "INSERT INTO embedding_publications(session_id, model, dims, generation_id, revision, expected_episode_count, completed_at)"
        " VALUES ('s', 'm', 2, 'g', 1, 2, '2026-08-01T00:00:00+00:00')"
    )
    connection.execute("UPDATE search_meta SET schema_generation = 'obsolete'")
    connection.close()

    rebuilt = open_search_database(path)
    try:
        assert rebuilt.execute("SELECT schema_generation FROM search_meta").fetchone()[0] == SCHEMA_GENERATION
        rows = rebuilt.execute("SELECT session_id, episode_ordinal, content_hash, start_order_time_us FROM episode_embeddings").fetchall()
        # Only locatable vectors carry; publications never do, so nothing is
        # served until the projector confirms each session again.
        assert [tuple(row) for row in rows] == [("s", 0, "h0", 1_000)]
        assert rebuilt.execute("SELECT COUNT(*) FROM embedding_publications").fetchone()[0] == 0
    finally:
        rebuilt.close()
    assert not any(tmp_path.glob("search.db.previous*"))


def test_corrupt_store_is_discarded_without_carrying_anything(tmp_path):
    path = tmp_path / "search.db"
    path.write_bytes(b"not a database" * 100)

    rebuilt = open_search_database(path)
    try:
        assert rebuilt.execute("SELECT COUNT(*) FROM episode_embeddings").fetchone()[0] == 0
    finally:
        rebuilt.close()
    assert not any(tmp_path.glob("search.db.previous*"))


def test_a_previous_generation_store_is_discarded_and_its_embeddings_carry_over(tmp_path):
    """The v6 layout (session_index, searchable lane, string event keys) is not migrated."""

    path = tmp_path / "search.db"
    old = sqlite3.connect(path)
    old.executescript(
        """
        CREATE TABLE search_meta (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1), schema_version INTEGER NOT NULL,
            schema_generation TEXT NOT NULL, store_id TEXT NOT NULL, updated_at TEXT NOT NULL, fts_analyzed_pages INTEGER
        );
        INSERT INTO search_meta VALUES (1, 1, 'searchd-v6-render-references-time-ordered-fast-fts',
            '11111111-1111-4111-8111-111111111111', '2026-12-01T00:00:00+00:00', NULL);
        CREATE TABLE session_index (session_id TEXT PRIMARY KEY, generation_id TEXT NOT NULL);
        INSERT INTO session_index VALUES ('s', 'g');
        CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, event_key TEXT NOT NULL UNIQUE, session_id TEXT);
        CREATE TABLE searchable_events (source_event_id INTEGER PRIMARY KEY, fast_key INTEGER NOT NULL UNIQUE);
        CREATE TABLE projection_membership (session_id TEXT, object_id TEXT, PRIMARY KEY(session_id, object_id));
        CREATE TABLE indexed_objects (object_id TEXT PRIMARY KEY);
        CREATE TABLE episode_embeddings (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, owner_id TEXT NOT NULL, generation_id TEXT NOT NULL,
            revision INTEGER NOT NULL, episode_ordinal INTEGER NOT NULL, event_index_start INTEGER, event_index_end INTEGER,
            start_order_time_us INTEGER, model TEXT NOT NULL, dims INTEGER NOT NULL, content_hash TEXT NOT NULL,
            embedding BLOB NOT NULL, updated_at TEXT NOT NULL, UNIQUE(session_id, episode_ordinal, model)
        );
        INSERT INTO episode_embeddings(session_id, owner_id, generation_id, revision, episode_ordinal, start_order_time_us,
            model, dims, content_hash, embedding, updated_at)
        VALUES ('s', '42', 'g', 1, 0, 1000, 'm', 2, 'h0', X'0000803F00000000', '2026-08-01T00:00:00+00:00');
        """
    )
    old.commit()
    old.close()

    rebuilt = open_search_database(path)
    try:
        assert rebuilt.execute("SELECT schema_generation FROM search_meta").fetchone()[0] == "searchd-v7-narrow-time-keyed"
        tables = {row[0] for row in rebuilt.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
        assert {"sessions", "objects", "events", "events_fts"} <= tables
        assert tables.isdisjoint(
            {"session_index", "searchable_events", "searchable_events_fts", "projection_membership", "indexed_objects"}
        )
        assert "event_key" not in {row[1] for row in rebuilt.execute("PRAGMA table_info(events)")}
        assert [tuple(row) for row in rebuilt.execute("SELECT session_id, content_hash FROM episode_embeddings")] == [("s", "h0")]
    finally:
        rebuilt.close()
    assert not any(tmp_path.glob("search.db.previous*"))


def test_contentless_delete_fts_round_trips_phrase_near_and_bm25(tmp_path):
    """The bootstrapped SQLite used by the image must support contentless-delete."""

    connection = open_search_database(tmp_path / "search.db")
    try:
        connection.execute("INSERT INTO events_fts(rowid, content_text, tool_output_text) VALUES (1, 'alpha beta gamma', 'delta')")
        connection.execute("INSERT INTO events_fts(rowid, content_text, tool_output_text) VALUES (2, 'alpha unrelated beta', 'epsilon')")
        assert [tuple(row) for row in connection.execute("SELECT rowid FROM events_fts WHERE events_fts MATCH '\"alpha beta\"'")] == [(1,)]
        assert (
            connection.execute("SELECT rowid, bm25(events_fts) FROM events_fts WHERE events_fts MATCH 'NEAR(alpha beta, 1)'").fetchall()[0][
                0
            ]
            == 1
        )
        assert [tuple(row) for row in connection.execute("SELECT rowid FROM events_fts WHERE events_fts MATCH 'epsilon'")] == [(2,)]

        store = SearchStore(connection)
        session_id = str(uuid4())
        _publish_visibility_fixture(
            store,
            session_id=session_id,
            environment="local",
            hidden=False,
            test_scope_visible=False,
            order_time_us=int(datetime.now(UTC).timestamp() * 1_000_000),
        )
        assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'scope'").fetchone()[0] == 1
        store.delete_session(session_id=session_id)
        assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'scope'").fetchone()[0] == 0
    finally:
        connection.close()


def test_episode_embeddings_deduplicate_exact_replays(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    published_generation = str(uuid4())
    owner_id = "owner-1"
    try:
        connection.execute(
            """
            INSERT INTO sessions (
                session_id, generation_id, owner_id, desired_revision, indexed_through,
                object_count, object_set_hash, event_count, user_messages, assistant_messages,
                tool_calls, is_sidechain, project, provider, environment, cwd, git_repo,
                started_at, published_at
            ) VALUES (?, ?, ?, 1, 1, 1, 'hash', 2, 1, 1, 0, 0, 'proj', 'codex', 'local', NULL, NULL, ?, ?)
            """,
            (session_id, published_generation, owner_id, "2026-01-01T00:00:00+00:00", "2026-01-01T00:00:00+00:00"),
        )
        first = store.write_episode_embeddings(
            session_id=session_id,
            owner_id=owner_id,
            generation_id=published_generation,
            revision=1,
            model="test-model",
            dims=2,
            episodes=[
                {
                    "episode_ordinal": 0,
                    "event_index_start": 0,
                    "event_index_end": 1,
                    "start_order_time_us": 100,
                    "content_hash": "a" * 64,
                    "embedding": np.array([1, 0], dtype=np.float32).tobytes(),
                },
                {
                    "episode_ordinal": 1,
                    "event_index_start": 2,
                    "event_index_end": 3,
                    "start_order_time_us": 200,
                    "content_hash": "b" * 64,
                    "embedding": np.array([0, 1], dtype=np.float32).tobytes(),
                },
            ],
        )
        assert first == {"written": 2, "skipped": 0}
        identity = store.read_episode_embedding_hashes(session_id=session_id, model="test-model")
        assert identity == {
            "hashes": {"0": "a" * 64, "1": "b" * 64},
            "published_generation_id": published_generation,
            "published_revision": "1",
        }
        with pytest.raises(ValueError, match="published session identity"):
            store.write_episode_embeddings(
                session_id=session_id,
                owner_id=owner_id,
                generation_id=published_generation,
                revision=2,
                model="test-model",
                dims=2,
                episodes=[],
            )
        replay = store.write_episode_embeddings(
            session_id=session_id,
            owner_id=owner_id,
            generation_id=published_generation,
            revision=1,
            model="test-model",
            dims=2,
            episodes=[
                {
                    "episode_ordinal": 0,
                    "event_index_start": 0,
                    "event_index_end": 1,
                    "start_order_time_us": 100,
                    "content_hash": "a" * 64,
                    "embedding": np.array([1, 0], dtype=np.float32).tobytes(),
                }
            ],
        )
        # A true replay -- same generation, same text -- still costs nothing.
        assert replay == {"written": 0, "skipped": 1}
    finally:
        connection.close()


def test_episode_embeddings_refresh_revision_on_unchanged_hash(tmp_path):
    """A revision bump exposes reusable hashes and moves the vector to the new fence."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    owner_id = "owner-1"
    episode = {
        "episode_ordinal": 0,
        "event_index_start": 0,
        "event_index_end": 1,
        "start_order_time_us": 100,
        "content_hash": "a" * 64,
        "embedding": np.array([1, 0], dtype=np.float32).tobytes(),
    }
    try:
        connection.execute(
            """
            INSERT INTO sessions (
                session_id, generation_id, owner_id, desired_revision, indexed_through,
                object_count, object_set_hash, event_count, user_messages, assistant_messages,
                tool_calls, is_sidechain, project, provider, environment, cwd, git_repo,
                started_at, published_at
            ) VALUES (?, ?, ?, 1, 1, 1, 'hash', 2, 1, 1, 0, 0, 'proj', 'codex', 'local', NULL, NULL, ?, ?)
            """,
            (session_id, generation_id, owner_id, "2026-01-01T00:00:00+00:00", "2026-01-01T00:00:00+00:00"),
        )
        assert store.write_episode_embeddings(
            session_id=session_id,
            owner_id=owner_id,
            generation_id=generation_id,
            revision=1,
            model="test-model",
            dims=2,
            complete=True,
            desired_episode_ordinals=[0],
            episodes=[episode],
        ) == {"written": 1, "skipped": 0}

        connection.execute(
            "UPDATE sessions SET desired_revision = 2, indexed_through = 2 WHERE session_id = ?",
            (session_id,),
        )
        assert store.read_episode_embedding_hashes(
            session_id=session_id,
            model="test-model",
            dims=2,
        )["hashes"] == {"0": "a" * 64}
        assert store.write_episode_embeddings(
            session_id=session_id,
            owner_id=owner_id,
            generation_id=generation_id,
            revision=2,
            model="test-model",
            dims=2,
            complete=True,
            desired_episode_ordinals=[0],
            reused_episodes=[{key: value for key, value in episode.items() if key != "embedding"}],
            episodes=[],
        ) == {"written": 1, "skipped": 0}
        row = connection.execute(
            "SELECT revision FROM episode_embeddings WHERE session_id = ? AND episode_ordinal = 0 AND model = 'test-model'",
            (session_id,),
        ).fetchone()
        publication = connection.execute(
            "SELECT revision FROM embedding_publications WHERE session_id = ? AND model = 'test-model'",
            (session_id,),
        ).fetchone()
        assert (row["revision"], publication["revision"]) == (2, 2)
    finally:
        connection.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("limit,page_bytes", [(1, 1_000_000), (1_000, 2_500)])
async def test_embedding_source_reads_only_the_fenced_published_projection(tmp_path, monkeypatch, limit, page_bytes):
    monkeypatch.setattr("zerg.searchd.store._EMBEDDING_SOURCE_PAGE_BYTES", page_bytes)
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await _start_with_resident_index(daemon)
    client = CatalogClient(socket_path)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    source_epoch = str(uuid4())
    object_id = hashlib.sha256(b"embedding-source").hexdigest()
    records = []
    for index, position in enumerate((153, 153, 0, 0)):
        record = {
            **_records("published semantic source")[index % 2],
            "event_id": f"event-{index}",
            "record_ordinal": index,
            "order_time_us": 1_720_780_400_000_000 + index // 2,
            "source_position": position,
            "event_subordinal": index % 2,
            "content_text": f"published event {index}\n" * 150,
        }
        if index == 1:
            record.update(content_text=None, tool_name="Bash", tool_output_text="native tool output\n" * 150)
        elif index == 2:
            record.update(role="assistant", interaction_kind="provider_system", content_text=None)
        records.append(record)
    index_params = {
        "session_id": session_id,
        "generation_id": generation_id,
        "object_id": object_id,
        "desired_revision": "7",
        "provider": "codex",
        "machine_id": "machine",
        "project": "longhouse",
        "environment": "local",
        "cwd": None,
        "git_repo": None,
        "opaque_source_id": "source.jsonl",
        "source_epoch": source_epoch,
        "records": records,
    }
    try:
        await client.call("search.index.object.v2", index_params)
        published = await client.call(
            "search.index.publish.v2",
            {
                "session_id": session_id,
                "generation_id": generation_id,
                "owner_id": "owner-1",
                "desired_revision": "7",
                "object_count": 1,
                "object_set_hash": object_set_hash([object_id]),
                "event_count": len(records),
                "project": "longhouse",
                "provider": "codex",
                "environment": "local",
                "cwd": None,
                "git_repo": None,
                "started_at": "2026-01-01T00:00:00+00:00",
                "hidden_from_default_timeline": False,
                "origin_kind": None,
            },
        )
        assert published["published"] is True
        # Staged rows in the same generation must not enter this publication.
        await client.call(
            "search.index.object.v2",
            {
                **index_params,
                "object_id": hashlib.sha256(b"unpublished-embedding-source").hexdigest(),
                "desired_revision": "8",
                "records": _records("unpublished source"),
            },
        )
        expected_records = [
            {
                "timestamp": record["order_time_us"],
                "machine_id": "machine",
                "provider": "codex",
                "opaque_source_id": "source.jsonl",
                "source_epoch": source_epoch,
                "source_position": record["source_position"],
                "event_subordinal": record["event_subordinal"],
                "role": record["role"],
                "content_text": record["content_text"],
                "interaction_kind": record["interaction_kind"],
                "tool_name": record["tool_name"],
                "tool_output_text": record["tool_output_text"],
            }
            for record in records
        ]
        source_params = {
            "session_id": session_id,
            "expected_generation_id": None,
            "expected_revision": None,
            "after": None,
            "limit": limit,
        }
        retrieved = []
        for index, expected in enumerate(expected_records):
            page = await client.call("search.embedding.source.v2", source_params)
            assert page["generation_id"] == generation_id
            assert page["revision"] == "7"
            assert page["owner_id"] == "owner-1"
            assert page["provider"] == "codex"
            assert page["event_count"] == len(expected_records)
            # Both the row limit and the byte limit split tied native events.
            # Compare actual content, including empty/system and tool rows:
            # missing and duplicated rows must not cancel out in the count.
            assert page["records"] == [expected]
            assert page["has_more"] is (index + 1 < len(expected_records))
            retrieved.extend(page["records"])
            source_params.update(
                expected_generation_id=generation_id,
                expected_revision="7",
                after=page["next_cursor"],
            )
        assert retrieved == expected_records
        assert len(retrieved) == page["event_count"]
        with pytest.raises(CatalogRemoteError, match="revision changed"):
            await client.call("search.embedding.source.v2", {**source_params, "expected_revision": "8", "after": None})
    finally:
        await client.close()
        await daemon.close()
        socket_parent.rmdir()


def test_startup_prunes_every_inactive_embedding_space(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    try:
        for model in (ACTIVE_EMBEDDING_MODEL, "retired/model"):
            connection.execute(
                """
                INSERT INTO episode_embeddings(
                    session_id, owner_id, generation_id, revision, episode_ordinal,
                    event_index_start, event_index_end, start_order_time_us,
                    model, dims, content_hash, embedding, updated_at
                ) VALUES (?, '42', 'generation', 1, 0, 0, 1, 100, ?, 2, ?, ?, '2026-08-01T00:00:00+00:00')
                """,
                (model, model, hashlib.sha256(model.encode()).hexdigest(), np.array([1, 0], dtype="float32").tobytes()),
            )
        connection.commit()

        assert store.prune_inactive_embedding_spaces(active_model=ACTIVE_EMBEDDING_MODEL) == {
            "vectors": 1,
            "publications": 0,
        }
        assert connection.execute("SELECT model FROM episode_embeddings").fetchall()[0][0] == ACTIVE_EMBEDDING_MODEL
    finally:
        connection.close()


def test_complete_write_preserves_untouched_episodes_via_desired_ordinals(tmp_path):
    """Regression guard: a `complete=True` write must not delete episodes that
    are still current but weren't rewritten in this call. Before
    desired_episode_ordinals existed, `complete=True` pruned episode_embeddings
    down to just this call's own `episodes`, so any chunk whose hash already
    matched (and was therefore never re-sent) got silently deleted.
    """
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    published_generation = str(uuid4())
    owner_id = "owner-1"
    try:
        connection.execute(
            """
            INSERT INTO sessions (
                session_id, generation_id, owner_id, desired_revision, indexed_through,
                object_count, object_set_hash, event_count, user_messages, assistant_messages,
                tool_calls, is_sidechain, project, provider, environment, cwd, git_repo,
                started_at, published_at
            ) VALUES (?, ?, ?, 1, 1, 1, 'hash', 2, 1, 1, 0, 0, 'proj', 'codex', 'local', NULL, NULL, ?, ?)
            """,
            (session_id, published_generation, owner_id, "2026-01-01T00:00:00+00:00", "2026-01-01T00:00:00+00:00"),
        )
        # Seed two already-current episodes, as if a prior pass embedded them.
        store.write_episode_embeddings(
            session_id=session_id,
            owner_id=owner_id,
            generation_id=published_generation,
            revision=1,
            model="test-model",
            dims=2,
            episodes=[
                {
                    "episode_ordinal": 0,
                    "event_index_start": 0,
                    "event_index_end": 1,
                    "start_order_time_us": None,
                    "content_hash": "a" * 64,
                    "embedding": np.array([1, 0], dtype=np.float32).tobytes(),
                },
                {
                    "episode_ordinal": 1,
                    "event_index_start": 2,
                    "event_index_end": 3,
                    "start_order_time_us": None,
                    "content_hash": "b" * 64,
                    "embedding": np.array([0, 1], dtype=np.float32).tobytes(),
                },
            ],
        )

        # A later batch only rewrites ordinal 2 (a genuinely new chunk), but marks
        # the pass complete and declares the full desired set as [0, 1, 2].
        store.write_episode_embeddings(
            session_id=session_id,
            owner_id=owner_id,
            generation_id=published_generation,
            revision=1,
            model="test-model",
            dims=2,
            complete=True,
            desired_episode_ordinals=[0, 1, 2],
            episodes=[
                {
                    "episode_ordinal": 2,
                    "event_index_start": 4,
                    "event_index_end": 5,
                    "start_order_time_us": None,
                    "content_hash": "c" * 64,
                    "embedding": np.array([0, 0], dtype=np.float32).tobytes(),
                }
            ],
        )

        hashes = store.read_episode_embedding_hashes(session_id=session_id, model="test-model")["hashes"]
        assert hashes == {"0": "a" * 64, "1": "b" * 64, "2": "c" * 64}
    finally:
        connection.close()


def test_complete_write_without_desired_ordinals_still_prunes_stale_rows(tmp_path):
    """A truly final, single-call completion (no desired_episode_ordinals) must
    still delete a genuinely stale episode (one that no longer exists in the
    session), preserving the original prune behavior for the simple case.
    """
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    published_generation = str(uuid4())
    owner_id = "owner-1"
    try:
        connection.execute(
            """
            INSERT INTO sessions (
                session_id, generation_id, owner_id, desired_revision, indexed_through,
                object_count, object_set_hash, event_count, user_messages, assistant_messages,
                tool_calls, is_sidechain, project, provider, environment, cwd, git_repo,
                started_at, published_at
            ) VALUES (?, ?, ?, 1, 1, 1, 'hash', 2, 1, 1, 0, 0, 'proj', 'codex', 'local', NULL, NULL, ?, ?)
            """,
            (session_id, published_generation, owner_id, "2026-01-01T00:00:00+00:00", "2026-01-01T00:00:00+00:00"),
        )
        store.write_episode_embeddings(
            session_id=session_id,
            owner_id=owner_id,
            generation_id=published_generation,
            revision=1,
            model="test-model",
            dims=2,
            episodes=[
                {
                    "episode_ordinal": 0,
                    "event_index_start": 0,
                    "event_index_end": 1,
                    "start_order_time_us": None,
                    "content_hash": "a" * 64,
                    "embedding": np.array([1, 0], dtype=np.float32).tobytes(),
                },
                {
                    "episode_ordinal": 1,
                    "event_index_start": 2,
                    "event_index_end": 3,
                    "start_order_time_us": None,
                    "content_hash": "b" * 64,
                    "embedding": np.array([0, 1], dtype=np.float32).tobytes(),
                },
            ],
        )

        store.write_episode_embeddings(
            session_id=session_id,
            owner_id=owner_id,
            generation_id=published_generation,
            revision=1,
            model="test-model",
            dims=2,
            complete=True,
            episodes=[
                {
                    "episode_ordinal": 0,
                    "event_index_start": 0,
                    "event_index_end": 1,
                    "start_order_time_us": None,
                    "content_hash": "a" * 64,
                    "embedding": np.array([1, 0], dtype=np.float32).tobytes(),
                }
            ],
        )

        hashes = store.read_episode_embedding_hashes(session_id=session_id, model="test-model")["hashes"]
        assert hashes == {"0": "a" * 64}
    finally:
        connection.close()


def _plan(connection, sql, params=()):
    return [str(row[3]) for row in connection.execute(f"EXPLAIN QUERY PLAN {sql}", params).fetchall()]


def _traced_statements(connection, action):
    """Run `action` and return the SELECT statements it executed, parameters inlined."""

    statements: list[str] = []
    connection.set_trace_callback(lambda sql: statements.append(sql) if sql.lstrip().upper().startswith(("SELECT", "WITH")) else None)
    try:
        action()
    finally:
        connection.set_trace_callback(None)
    return statements


def _dogfood_statistics(connection) -> None:
    """Statistics shaped like david010's store, so plans are the ones production would pick."""

    connection.execute("ANALYZE")
    connection.execute("DELETE FROM sqlite_stat1")
    connection.executemany(
        "INSERT INTO sqlite_stat1(tbl, idx, stat) VALUES (?, ?, ?)",
        [
            ("sessions", "ix_sessions_owner_revision", "31000 31000 1 1"),
            ("sessions", "sqlite_autoindex_sessions_1", "31000 1"),
            ("objects", "ix_objects_session", "305000 10 1"),
            ("objects", "sqlite_autoindex_objects_1", "305000 1"),
            ("events", "ix_events_session", "5983271 190 1"),
            ("events", "sqlite_autoindex_events_1", "5983271 20 1"),
        ],
    )
    connection.execute("ANALYZE sqlite_schema")


def _no_full_scan(details, *, allowed=()):
    """Plan steps that read a whole events/sessions/objects table; `allowed` names aliases the query walks end to end."""

    return [
        d
        for d in details
        if d.split(" ")[0] == "SCAN"
        and d.split(" ")[1] in {"e", "s", "o", "events", "sessions", "objects"}
        and d.split(" ")[1] not in allowed
    ]


def test_session_object_counts_use_object_indexes(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    try:
        _dogfood_statistics(connection)
        details = _plan(connection, _SESSION_OBJECT_COUNTS_SQL, (1, "generation", 7, 7))
        assert not _no_full_scan(details, allowed=("o",)), details
        assert any("ix_objects_session" in detail and "sid=?" in detail for detail in details), details
        assert any("e USING" in detail and "autoindex" in detail and "oid=?" in detail for detail in details), details
    finally:
        connection.close()


def test_recall_context_walks_the_session_key_index_without_a_sort(tmp_path):
    """A card's anchor and neighbours are one index range, not a sort of the session's later events.

    The OR-spelled position predicate planned a MULTI-INDEX OR plus a temp B-tree over every later event, which took
    7-11 s per card on large david010 sessions and pushed every recall past the 5 s route fuse.
    """

    connection = open_search_database(tmp_path / "search.db")
    try:
        _dogfood_statistics(connection)
        statements = {
            "target": (_CONTEXT_TARGET_SQL, (1, "session", "generation", "42")),
            "position": (_CONTEXT_TARGET_BY_POSITION_SQL, ("session", "generation", "42", 0)),
            "before": (_CONTEXT_BEFORE_SQL, ("session", "generation", "42", 5, 3)),
            "after": (_CONTEXT_AFTER_SQL, ("session", "generation", "42", 5, 3)),
        }
        for name, (sql, params) in statements.items():
            details = _plan(connection, sql, params)
            assert not any("TEMP B-TREE" in detail or "MULTI-INDEX OR" in detail for detail in details), (name, details)
            assert not _no_full_scan(details), (name, details)
            # The position must bound the index range itself; without it the walk covers the whole session.
            assert any("ix_events_session" in detail and "key" in detail and "sid=?" in detail for detail in details), (name, details)
    finally:
        connection.close()


def test_search_walks_fts_rowids_newest_first_with_the_window_as_a_rowid_range(tmp_path):
    """The walk must stop at its rowid-descending candidate limit, and a window bounds that same rowid."""

    connection = open_search_database(tmp_path / "search.db")
    try:
        _dogfood_statistics(connection)
        params = ("search db", "42", None, None, 0, 0, None, None, None, None, None, None, 1 << 40, (1 << 63) - 1, _CANDIDATE_CEILING, 10)
        details = _plan(connection, _SEARCH_SQL, params)
        # 192: rowid-descending order; the bounds on the FTS rowid are part of the walk itself.
        walk = [detail for detail in details if "events_fts" in detail and "VIRTUAL TABLE INDEX" in detail]
        assert walk and all("192:" in detail for detail in walk), details
        assert not any("TEMP B-TREE FOR ORDER BY" in detail and "events_fts" in detail for detail in details), details
        # Every filter reaches its row by primary key: event, then session, then object.
        assert any(detail.startswith("SEARCH e USING INTEGER PRIMARY KEY") for detail in details), details
        assert any(detail.startswith("SEARCH s USING INTEGER PRIMARY KEY") for detail in details), details
        assert any(detail.startswith("SEARCH o USING INTEGER PRIMARY KEY") for detail in details), details
        assert not _no_full_scan(details), details
        walk_sql, _, _ = _SEARCH_SQL.partition("), session_best AS (")
        assert "LEFT JOIN" not in walk_sql
        assert "events_fts.rowid >= ?" in walk_sql and "events_fts.rowid < ?" in walk_sql
    finally:
        connection.close()


def test_worklog_reads_a_key_range_not_every_session(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    try:
        now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
        for _ in range(3):
            _publish_visibility_fixture(
                store, session_id=str(uuid4()), environment="local", hidden=False, test_scope_visible=False, order_time_us=now_us
            )
        window = {"owner_id": "42", "window_start_us": now_us - 10, "window_end_us": now_us + 10, "include_test": False}
        _dogfood_statistics(connection)
        for method in (store._worklog_sessions, store._worklog_events):
            statements = _traced_statements(connection, lambda method=method: method(cursor=None, limit=10, **window))
            assert statements
            for statement in statements:
                details = _plan(connection, statement)
                assert not _no_full_scan(details), (method.__name__, details)
                assert any(detail.startswith("SEARCH e USING INTEGER PRIMARY KEY") and "rowid>?" in detail for detail in details), details
    finally:
        connection.close()


def test_candidate_walk_and_filters_never_read_event_text(tmp_path):
    """The walk reads narrow integer-keyed rows; text lives only in the render objects and the FTS index."""

    connection = open_search_database(tmp_path / "search.db")
    try:
        for table in ("events", "objects", "sessions"):
            columns = {str(row[1]) for row in connection.execute(f"PRAGMA table_info({table})").fetchall()}
            assert not columns & {"content_text", "tool_output_text", "tool_input_text"}, table
        event_columns = {str(row[1]) for row in connection.execute("PRAGMA table_info(events)").fetchall()}
        # No per-event copy of anything the session or object already says.
        assert not event_columns & {
            "event_key",
            "session_id",
            "generation_id",
            "opaque_source_id",
            "source_epoch",
            "cwd",
            "git_repo",
            "project",
            "environment",
            "machine_id",
            "provider",
            "order_time_us",
        }, event_columns
        assert {str(row[1]) for row in connection.execute("PRAGMA index_list(events)")} >= {"ix_events_session"}
        assert len(connection.execute("PRAGMA index_list(events)").fetchall()) == 2  # (sid, key) and UNIQUE(oid, record_ordinal)
    finally:
        connection.close()


def test_a_window_is_a_rowid_range_that_includes_events_indexed_late(tmp_path):
    """An old event indexed after newer ones keeps its own time as its key: it sorts and filters by that time."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    try:
        day = 86_400_000_000
        base = 1_800_000_000_000_000
        sessions = {}
        # Newest first, as a newest-first rebuild indexes: the oldest session lands last.
        for name, order_time_us in (("new", base), ("mid", base - 10 * day), ("old", base - 40 * day)):
            session_id = str(uuid4())
            sessions[name] = session_id
            _publish_visibility_fixture(
                store,
                session_id=session_id,
                environment="local",
                hidden=False,
                test_scope_visible=False,
                order_time_us=order_time_us,
                text="late needle",
            )
        keys = {
            name: connection.execute(
                "SELECT MIN(e.key) FROM events e JOIN sessions s ON s.sid = e.sid WHERE s.session_id = ?", (session_id,)
            ).fetchone()[0]
            for name, session_id in sessions.items()
        }
        assert keys["old"] < keys["mid"] < keys["new"]
        assert keys["old"] >> 11 == base - 40 * day and keys["new"] >> 11 == base

        def found(**window):
            result = store.search(**{**_search_params("needle"), **window})
            return [row["session_id"] for row in result["results"]]

        assert found() == [sessions["new"], sessions["mid"], sessions["old"]]
        assert found(window_start_us=base - 20 * day) == [sessions["new"], sessions["mid"]]
        assert found(window_end_us=base - 20 * day) == [sessions["old"]]
        assert found(window_start_us=base - 50 * day, window_end_us=base - 30 * day) == [sessions["old"]]
        assert found(window_start_us=base - 30 * day, window_end_us=base - 20 * day) == []
        # The window's end is exclusive and its start inclusive, to the microsecond.
        assert found(window_start_us=base - 40 * day, window_end_us=base - 40 * day + 1) == [sessions["old"]]
        assert found(window_start_us=base - 40 * day + 2, window_end_us=base - 10 * day) == []
        # The same window bounds the worklog.
        old_day = store._worklog_sessions(
            owner_id="42", window_start_us=base - 41 * day, window_end_us=base - 39 * day, include_test=False, cursor=None, limit=10
        )
        assert [row["session_id"] for row in old_day["items"]] == [sessions["old"]]
    finally:
        connection.close()


def test_events_at_one_microsecond_get_distinct_keys_and_keep_their_time(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    try:
        first = store._allocate_fast_key(5_000)
        connection.execute(
            "INSERT INTO events(key, sid, oid, record_ordinal, source_position, event_subordinal, role, event_id)"
            " VALUES (?, 1, 1, 0, 0, 0, 'user', 'a')",
            (first,),
        )
        second = store._allocate_fast_key(5_000)
        assert (first >> 11, second >> 11) == (5_000, 5_000)
        assert first != second and second > first
        with pytest.raises(ValueError):
            store._allocate_fast_key(1 << 52)
    finally:
        connection.close()


def test_search_page_snippets_are_built_only_for_the_returned_page(tmp_path):
    """Snippet cost must not scale with the candidate window.

    Real events carry multi-KB tool output, so building snippets for every
    candidate made search cost track stored text rather than results — enough to
    blow the deadline on hosted data even with ranking already bounded.
    """

    candidate_source, _, remainder = _SEARCH_SQL.partition("), top AS (")
    assert "snippet(" not in candidate_source, "candidate walk must not build snippets"
    assert "snippet(" not in remainder, "contentless FTS snippets are built after hydration"


@pytest.mark.asyncio
async def test_search_reads_remain_live_while_projection_writer_is_busy(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await _start_with_resident_index(daemon)
    writer_started = threading.Event()
    release_writer = threading.Event()

    def block_writer():
        writer_started.set()
        release_writer.wait(timeout=2)

    blocked = asyncio.create_task(daemon._run(block_writer))
    client = CatalogClient(socket_path)
    try:
        assert await asyncio.to_thread(writer_started.wait, 1)
        worklog = await asyncio.wait_for(
            client.call(
                "worklog.day.v2",
                {
                    "owner_id": "42",
                    "window_start_us": 1_720_780_399_000_000,
                    "window_end_us": 1_720_780_401_000_000,
                    "include_test": False,
                    "section": "sessions",
                    "snapshot_id": None,
                    "offset": 0,
                    "limit": 100,
                },
            ),
            timeout=0.2,
        )
        assert worklog["items"] == []
        assert not blocked.done()
    finally:
        release_writer.set()
        await blocked
        await client.close()
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_timed_out_search_is_interrupted_before_later_reads(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await _start_with_resident_index(daemon)
    assert daemon._all_read_workers
    client = CatalogClient(socket_path)

    def slow_search(connection, **_params):
        connection.execute("BEGIN")
        return connection.execute(
            """
            WITH RECURSIVE counter(value) AS (
                SELECT 0 UNION ALL SELECT value + 1 FROM counter WHERE value < 100000000
            )
            SELECT SUM(value) FROM counter
            """
        ).fetchone()

    original_searches = [worker.store.search for worker in daemon._all_read_workers]
    for worker in daemon._all_read_workers:
        worker.store.search = lambda connection=worker.connection, **params: slow_search(connection, **params)
    try:
        with pytest.raises((CatalogRemoteError, CatalogUnavailable)) as timeout:
            await client.call("search.query.v2", _search_params("slow"), timeout_seconds=0.05)
        if isinstance(timeout.value, CatalogRemoteError):
            assert timeout.value.code == "deadline_exceeded"
        for worker, original_search in zip(daemon._all_read_workers, original_searches, strict=True):
            worker.store.search = original_search
        ping = await client.call("search.ping.v2", timeout_seconds=0.2)
        assert ping["ready"] is True
        assert all(worker.connection.in_transaction is False for worker in daemon._all_read_workers)
        for _ in range(20):
            assert daemon._read_workers is not None
            queued_workers = list(daemon._read_workers._queue)
            if len(queued_workers) == len(daemon._all_read_workers):
                break
            await asyncio.sleep(0.01)
        assert sorted(id(worker) for worker in queued_workers) == sorted(id(worker) for worker in daemon._all_read_workers)
    finally:
        for worker, original_search in zip(daemon._all_read_workers, original_searches, strict=True):
            worker.store.search = original_search
        await client.close()
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_lexical_search_serves_while_the_resident_vectors_are_still_loading(tmp_path, monkeypatch):
    """A restart must not hold lexical search at 503 for the length of the dense load.

    The vector load reads every embedding blob (seconds on a large store) and
    lexical search never touches it. Until it lands, a dense query is an
    explicit `dense_index_unavailable`, never an empty success.
    """

    from zerg.searchd.dense_index import ResidentEpisodeIndex

    release_load = threading.Event()
    original_load = ResidentEpisodeIndex.load

    def gated_load(self, connection):
        if not release_load.wait(timeout=5.0):
            raise AssertionError("the resident vector load was waited on before the socket was published")
        original_load(self, connection)

    monkeypatch.setattr(ResidentEpisodeIndex, "load", gated_load)
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    client = CatalogClient(socket_path)
    vector = np.zeros(ACTIVE_EMBEDDING_DIMS, dtype=np.float32)
    vector[0] = 1.0
    dense_query = {
        "model": ACTIVE_EMBEDDING_MODEL,
        "owner_id": "42",
        "dims": ACTIVE_EMBEDDING_DIMS,
        "query_embedding": base64.b64encode(vector.tobytes()).decode("ascii"),
        "limit": 5,
        "project": None,
        "provider": None,
        "environment": None,
        "exclude_environments": None,
        "since_iso": None,
    }
    try:
        await asyncio.wait_for(daemon.start(), timeout=2.0)
        ping = await client.call("search.ping.v2", timeout_seconds=1.0)
        assert ping["ready"] is True
        assert ping["dense_index_ready"] is False
        lexical = await client.call("search.query.v2", _search_params("anything"), timeout_seconds=1.0)
        assert lexical["results"] == []
        with pytest.raises(CatalogRemoteError) as loading:
            await client.call("search.embedding.query.v2", dense_query, timeout_seconds=1.0)
        assert loading.value.code == "dense_index_unavailable"

        release_load.set()
        for _ in range(200):
            if (await client.call("search.ping.v2", timeout_seconds=1.0))["dense_index_ready"]:
                break
            await asyncio.sleep(0.01)
        dense = await client.call("search.embedding.query.v2", dense_query, timeout_seconds=1.0)
        assert dense["results"] == []
        assert dense["coverage"]["integrity_ready"] is True
    finally:
        release_load.set()
        await client.close()
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_rpc_enforces_space_and_refreshes_after_write_and_delete(tmp_path):
    """The daemon wiring, not a hand-called index load, owns snapshot freshness."""

    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await _start_with_resident_index(daemon)
    client = CatalogClient(socket_path)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    owner_id = "42"
    vector = np.zeros(ACTIVE_EMBEDDING_DIMS, dtype=np.float32)
    vector[0] = 1.0

    def publish_stub() -> None:
        assert daemon._connection is not None
        daemon._connection.execute(
            """
            INSERT INTO sessions(
                session_id, generation_id, owner_id, desired_revision, indexed_through,
                object_count, object_set_hash, event_count, user_messages, assistant_messages,
                tool_calls, is_sidechain, project, provider, environment, cwd, git_repo,
                started_at, published_at
            ) VALUES (?, ?, ?, 1, 1, 1, 'hash', 2, 1, 1, 0, 0,
                      'longhouse', 'codex', 'local', NULL, NULL, ?, ?)
            """,
            (session_id, generation_id, owner_id, "2026-08-01T00:00:00+00:00", "2026-08-01T00:00:00+00:00"),
        )
        daemon._connection.commit()
        assert daemon._dense_index is not None
        daemon._dense_index.load(daemon._connection)

    query_params = {
        "model": ACTIVE_EMBEDDING_MODEL,
        "owner_id": owner_id,
        "dims": ACTIVE_EMBEDDING_DIMS,
        "query_embedding": base64.b64encode(vector.tobytes()).decode("ascii"),
        "limit": 5,
        "project": None,
        "provider": None,
        "environment": None,
        "exclude_environments": None,
        "since_iso": None,
    }
    try:
        await daemon._run(publish_stub)
        # A session that has not been embedded yet makes the corpus less fresh,
        # not wrong. It used to refuse every dense query in the store; now the
        # query runs and the shortfall is reported back to the caller.
        unpublished = await client.call("search.embedding.query.v2", query_params)
        assert unpublished["results"] == []
        assert unpublished["coverage"]["integrity_ready"] is True
        assert unpublished["coverage"]["complete"] is False
        assert unpublished["coverage"]["unpublished_sessions"] == 1
        assert unpublished["coverage"]["missing_session_ids"] == [session_id]

        with pytest.raises(CatalogRemoteError) as mismatch:
            await client.call("search.embedding.query.v2", {**query_params, "model": "wrong-space"})
        assert mismatch.value.code == "embedding_space_mismatch"

        write_params = {
            "session_id": session_id,
            "owner_id": owner_id,
            "generation_id": generation_id,
            "revision": "1",
            "model": ACTIVE_EMBEDDING_MODEL,
            "dims": ACTIVE_EMBEDDING_DIMS,
            "complete": True,
            "desired_episode_ordinals": [0],
            "reused_episodes": [],
            "episodes": [
                {
                    "episode_ordinal": 0,
                    "event_index_start": 0,
                    "event_index_end": 1,
                    "start_order_time_us": 1,
                    "content_hash": "a" * 64,
                    "embedding": base64.b64encode(vector.tobytes()).decode("ascii"),
                }
            ],
        }
        with pytest.raises(CatalogRemoteError) as write_mismatch:
            await client.call("search.embedding.write.v2", {**write_params, "model": "wrong-space"})
        assert write_mismatch.value.code == "embedding_space_mismatch"
        with pytest.raises(CatalogRemoteError) as hashes_mismatch:
            await client.call(
                "search.embedding.hashes.v2",
                {"session_id": session_id, "model": "wrong-space", "dims": ACTIVE_EMBEDDING_DIMS},
            )
        assert hashes_mismatch.value.code == "embedding_space_mismatch"

        await client.call("search.embedding.write.v2", write_params)
        query_result = await client.call("search.embedding.query.v2", query_params)
        assert [row["session_id"] for row in query_result["results"]] == [session_id]
        assert query_result["store_id"] == (await client.call("search.ping.v2"))["store_id"]
        assert query_result["schema_generation"] == SCHEMA_GENERATION
        assert query_result["coverage"] == {
            "integrity_ready": True,
            "complete": True,
            "unpublished_sessions": 0,
            "expected_sessions": 1,
            "published_sessions": 1,
            "expected_episodes": 1,
            "current_episodes": 1,
            "invalid_vectors": 0,
            "unnormalized_vectors": 0,
            "unlocatable_episodes": 0,
            "episode_count_mismatches": 0,
            "missing_session_ids": [],
            "stale": False,
        }

        await client.call("search.session.delete.v2", {"session_id": session_id})
        deleted_result = await client.call("search.embedding.query.v2", query_params)
        assert deleted_result["results"] == []
        assert deleted_result["coverage"]["integrity_ready"] is True
        assert deleted_result["coverage"]["complete"] is True
        assert deleted_result["coverage"]["expected_sessions"] == 0
    finally:
        await client.close()
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_refresh_coalesces_concurrent_writer_mutations(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    original_load = daemon._dense_index.load
    loads = 0

    def counted_load(connection):
        nonlocal loads
        loads += 1
        original_load(connection)

    daemon._dense_index.load = counted_load
    try:
        await asyncio.gather(*(daemon._run_with_dense_refresh(lambda value=value: {"value": value}) for value in range(12)))
        assert 1 <= loads < 12
        assert daemon._dense_index.coverage.integrity_ready is True
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_refresh_coalesced_unscoped_mutation_uses_one_full_load(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    original_load = daemon._dense_index.load
    full_loads = 0

    def counted_load(connection):
        nonlocal full_loads
        full_loads += 1
        original_load(connection)

    def unexpected_incremental(*_args, **_kwargs):
        raise AssertionError("unscoped coalesced batch must not incrementally refresh sessions")

    daemon._dense_index.load = counted_load
    daemon._dense_index.refresh_session = unexpected_incremental
    try:
        await asyncio.gather(
            daemon._run_with_dense_refresh(lambda **_kwargs: {"written": 1}, session_id=str(uuid4())),
            daemon._run_with_dense_refresh(lambda: {"reset": True}),
        )
        assert full_loads == 1
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_refresh_applies_session_writes_without_full_reloads(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    full_loads = 0
    original_load = daemon._dense_index.load

    def counted_load(connection):
        nonlocal full_loads
        full_loads += 1
        original_load(connection)

    daemon._dense_index.load = counted_load
    try:
        for session_id in (str(uuid4()) for _ in range(3)):
            assert daemon._connection is not None
            daemon._connection.execute(
                """
                INSERT INTO sessions(session_id, generation_id, owner_id, desired_revision, indexed_through,
                    object_count, object_set_hash, event_count, user_messages, assistant_messages, tool_calls,
                    is_sidechain, project, provider, environment, cwd, git_repo, started_at, published_at)
                VALUES (?, 'generation', '42', 1, 1, 1, 'hash', 1, 1, 0, 0, 0,
                    'longhouse', 'codex', 'local', NULL, NULL, '2026-08-01T00:00:00+00:00', '2026-08-01T00:00:00+00:00')
                """,
                (session_id,),
            )
            daemon._connection.execute(
                "INSERT INTO embedding_publications VALUES (?, ?, ?, 'generation', 1, 1, '2026-08-01T00:00:00+00:00')",
                (session_id, ACTIVE_EMBEDDING_MODEL, ACTIVE_EMBEDDING_DIMS),
            )
            daemon._connection.execute(
                """INSERT INTO episode_embeddings(session_id, owner_id, generation_id, revision, episode_ordinal,
                    event_index_start, event_index_end, start_order_time_us, model, dims, content_hash, embedding, updated_at)
                    VALUES (?, '42', 'generation', 1, 0, 0, 1, 1, ?, ?, ?, ?, '2026-08-01T00:00:00+00:00')""",
                (
                    session_id,
                    ACTIVE_EMBEDDING_MODEL,
                    ACTIVE_EMBEDDING_DIMS,
                    hashlib.sha256(session_id.encode()).hexdigest(),
                    np.eye(1, ACTIVE_EMBEDDING_DIMS, 0, dtype=np.float32).tobytes(),
                ),
            )
            daemon._connection.commit()
            await daemon._run_with_dense_refresh(lambda session_id=session_id: {"written": 1}, session_id=session_id)

        assert full_loads == 0
        assert daemon._dense_index.size == 3
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_failed_incremental_apply_stays_stale_until_one_full_reload_completes(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    original_apply = daemon._dense_index.refresh_session
    original_load = daemon._dense_index.load
    entered_load = threading.Event()
    release_load = threading.Event()
    full_loads = 0

    def failed_apply(*_args, **_kwargs):
        raise RuntimeError("forced incremental failure")

    def blocked_load(connection):
        nonlocal full_loads
        full_loads += 1
        entered_load.set()
        assert release_load.wait(timeout=2)
        original_load(connection)

    daemon._dense_index.refresh_session = failed_apply
    daemon._dense_index.load = blocked_load
    mutation = asyncio.create_task(daemon._run_with_dense_refresh(lambda session_id: {"written": 1}, session_id="session"))
    try:
        assert await asyncio.to_thread(entered_load.wait, 5)
        assert daemon._dense_index.coverage.stale is True
        assert full_loads == 1
        release_load.set()
        assert await mutation == {"written": 1}
        assert full_loads == 1
        assert daemon._dense_index.coverage.stale is False
    finally:
        release_load.set()
        daemon._dense_index.refresh_session = original_apply
        await asyncio.gather(mutation, return_exceptions=True)
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
@pytest.mark.parametrize("refresh", [False, lambda result: bool(result.get("device_identity_changed"))])
async def test_dense_refresh_skips_partial_embedding_batches(tmp_path, refresh):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    loads = 0
    original_load = daemon._dense_index.load

    def counted_load(connection):
        nonlocal loads
        loads += 1
        original_load(connection)

    daemon._dense_index.load = counted_load
    try:
        assert await daemon._run_with_dense_refresh(lambda: {"committed": True}, refresh=refresh) == {"committed": True}
        assert loads == 0
        assert daemon._dense_index.coverage.integrity_ready is True
        assert daemon._dense_index.coverage.stale is True
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_refresh_skips_noop_mutations(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    loads = 0
    original_load = daemon._dense_index.load

    def counted_load(connection):
        nonlocal loads
        loads += 1
        original_load(connection)

    daemon._dense_index.load = counted_load
    try:
        result = await daemon._run_with_dense_refresh(
            lambda: {"deleted": True, "changed": False},
            refresh=lambda value: bool(value["changed"]),
        )
        assert result == {"deleted": True, "changed": False}
        assert loads == 0
        assert daemon._dense_index.coverage.stale is False
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_refresh_defers_full_rebuild_while_a_corrupt_session_blocks_it(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    assert daemon._store is not None
    original_load = daemon._dense_index.load
    loads = 0

    def counted_load(connection):
        nonlocal loads
        loads += 1
        original_load(connection)

    daemon._dense_index.load = counted_load
    daemon._dense_index.invalidate(allow_stale_reads=False)
    daemon._dense_known_unservable = True
    daemon._dense_index._nonrelational_blocking_session_ids = frozenset({"bad-session"})
    try:
        # An unrelated session's write cannot repair a value-level defect, so
        # rebuilding the whole matrix for it only burns CPU behind a shut gate.
        result = await daemon._run_with_dense_refresh(lambda session_id: {"committed": True}, session_id="other-session")
        assert result == {"committed": True}
        assert loads == 0
        assert daemon._dense_index.coverage.integrity_ready is False
        assert daemon._dense_index.coverage.as_dict()["stale"] is True

        # Rewriting the blocking session is the only thing that can clear it.
        assert await daemon._run_with_dense_refresh(lambda session_id: {"committed": True}, session_id="bad-session") == {"committed": True}
        assert loads == 1
        assert daemon._dense_index.coverage.integrity_ready is True
        assert daemon._dense_known_unservable is False
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_refresh_retries_nonrelational_failure_only_for_blocking_session(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    assert daemon._store is not None
    original_load = daemon._dense_index.load
    loads = 0

    def counted_load(connection):
        nonlocal loads
        loads += 1
        original_load(connection)

    daemon._dense_index.load = counted_load
    daemon._dense_index.invalidate()
    daemon._dense_index._nonrelational_blocking_session_ids = frozenset({"bad-session"})
    daemon._dense_known_unservable = True
    daemon._store.embedding_snapshot_candidate_complete = lambda **_kwargs: True
    try:
        await daemon._run_with_dense_refresh(lambda session_id: {"session_id": session_id}, session_id="other-session")
        assert loads == 0
        await daemon._run_with_dense_refresh(lambda session_id: {"session_id": session_id}, session_id="bad-session")
        assert loads == 1
        assert daemon._dense_index.coverage.integrity_ready is True
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_refresh_does_not_treat_stale_relational_blockers_as_value_failures(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    assert daemon._store is not None
    original_load = daemon._dense_index.load
    loads = 0

    def counted_load(connection):
        nonlocal loads
        loads += 1
        original_load(connection)

    daemon._dense_index.load = counted_load
    daemon._dense_index.invalidate()
    daemon._dense_index._blocking_session_ids = frozenset({"old-missing-publication"})
    daemon._dense_index._nonrelational_blocking_session_ids = frozenset()
    daemon._dense_known_unservable = True
    daemon._store.embedding_snapshot_candidate_complete = lambda **_kwargs: True
    try:
        await daemon._run_with_dense_refresh(lambda session_id: {"session_id": session_id}, session_id="new-final-blocker")
        assert loads == 1
        assert daemon._dense_index.coverage.integrity_ready is True
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_refresh_retries_without_reopening_coverage_gate(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    original_load = daemon._dense_index.load
    attempts = 0

    def transient_load(connection):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise sqlite3.OperationalError("transient test failure")
        original_load(connection)

    daemon._dense_index.load = transient_load
    try:
        result = await daemon._run_with_dense_refresh(lambda: {"committed": True})
        assert result == {"committed": True}
        assert attempts == 2
        assert daemon._dense_index.coverage.integrity_ready is True
    finally:
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_searchd_close_acknowledges_committed_refresh_waiter(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_parent / "s")
    await _start_with_resident_index(daemon)
    assert daemon._dense_index is not None
    entered = threading.Event()
    release = threading.Event()

    def blocked_load(_connection):
        entered.set()
        assert release.wait(timeout=2)

    daemon._dense_index.load = blocked_load
    mutation = asyncio.create_task(daemon._run_with_dense_refresh(lambda: {"committed": True}))
    close_task: asyncio.Task[None] | None = None
    try:
        assert await asyncio.to_thread(entered.wait, 1)
        close_task = asyncio.create_task(daemon.close())
        assert await mutation == {"committed": True}
        release.set()
        await close_task
    finally:
        release.set()
        await asyncio.gather(mutation, return_exceptions=True)
        if close_task is not None:
            await asyncio.gather(close_task, return_exceptions=True)
        else:
            await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_dense_serves_last_validated_snapshot_until_coalesced_refresh_is_published(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await _start_with_resident_index(daemon)
    client = CatalogClient(socket_path)
    assert daemon._dense_index is not None
    original_load = daemon._dense_index.load
    entered = threading.Event()
    release = threading.Event()

    def blocked_load(connection):
        entered.set()
        assert release.wait(timeout=2)
        original_load(connection)

    daemon._dense_index.load = blocked_load
    mutation = asyncio.create_task(daemon._run_with_dense_refresh(lambda: {"committed": True}))
    vector = np.zeros(ACTIVE_EMBEDDING_DIMS, dtype=np.float32)
    vector[0] = 1.0
    query = {
        "model": ACTIVE_EMBEDDING_MODEL,
        "owner_id": "42",
        "dims": ACTIVE_EMBEDDING_DIMS,
        "query_embedding": base64.b64encode(vector.tobytes()).decode("ascii"),
        "limit": 5,
        "project": None,
        "provider": None,
        "environment": None,
        "exclude_environments": None,
        "since_iso": None,
    }
    try:
        assert await asyncio.to_thread(entered.wait, 1)
        assert daemon._dense_index.coverage.integrity_ready is True
        assert daemon._dense_index.coverage.stale is True
        stale = await client.call("search.embedding.query.v2", query)
        assert stale["coverage"]["integrity_ready"] is True
        assert stale["coverage"]["stale"] is True
        release.set()
        assert await mutation == {"committed": True}
        assert daemon._dense_index.coverage.integrity_ready is True
        assert daemon._dense_index.coverage.stale is False
    finally:
        release.set()
        await asyncio.gather(mutation, return_exceptions=True)
        await client.close()
        await daemon.close()
        socket_parent.rmdir()


@pytest.mark.asyncio
async def test_searchd_publishes_only_complete_generations_and_serves_search_worklog(tmp_path):
    socket_parent = Path("/tmp") / f"lhs-{uuid4().hex[:8]}"
    socket_parent.mkdir(mode=0o700)
    socket_path = socket_parent / "s"
    daemon = SearchDaemon(database_path=tmp_path / "search.db", socket_path=socket_path)
    await _start_with_resident_index(daemon)
    client = CatalogClient(socket_path)
    assert daemon._dense_index is not None
    dense_loads = 0
    original_dense_load = daemon._dense_index.load

    def counted_dense_load(connection):
        nonlocal dense_loads
        dense_loads += 1
        original_dense_load(connection)

    daemon._dense_index.load = counted_dense_load
    session_id = str(uuid4())
    generation_id = str(uuid4())
    source_epoch = str(uuid4())
    object_id = hashlib.sha256(b"render-object").hexdigest()
    try:
        ping = await client.call("search.ping.v2")
        assert ping["ready"] is True
        assert str(UUID(ping["store_id"])) == ping["store_id"]
        index_params = {
            "session_id": session_id,
            "generation_id": generation_id,
            "object_id": object_id,
            "desired_revision": "7",
            "provider": "codex",
            "machine_id": "cinder",
            "project": "longhouse",
            "environment": "local",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "opaque_source_id": "codex/session.jsonl",
            "source_epoch": source_epoch,
            "records": _records("find the speed database")
            + [
                {
                    "event_id": "event-3",
                    "record_ordinal": 2,
                    "order_time_us": 1_720_780_402_000_002,
                    "source_position": 12,
                    "event_subordinal": 0,
                    "role": "assistant",
                    "interaction_kind": "provider_tool_result",
                    "content_text": None,
                    "tool_name": "Bash",
                    "tool_output_text": "hiddenanchor command",
                    "tool_call_id": "tool-3",
                    "thread_id": "thread-subagent",
                    "branch_kind": "subagent",
                },
                {
                    "event_id": "event-4",
                    "record_ordinal": 3,
                    "order_time_us": 1_720_780_402_000_003,
                    "source_position": 13,
                    "event_subordinal": 0,
                    "role": "assistant",
                    "interaction_kind": "durable_assistant_message",
                    "content_text": "visible answer after hidden anchor",
                    "tool_name": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": "thread-subagent",
                    "branch_kind": "subagent",
                },
            ],
        }
        indexed = await client.call("search.index.object.v2", index_params)
        assert indexed["created"] is True
        replay = await client.call("search.index.object.v2", index_params)
        assert replay["exact_replay"] is True
        with pytest.raises(CatalogRemoteError, match="identity conflicts") as conflict:
            await client.call(
                "search.index.object.v2",
                {**index_params, "records": _records("different projection for the same immutable object")},
            )
        assert conflict.value.code == "invalid_request"
        base_publish = {
            "session_id": session_id,
            "generation_id": generation_id,
            "owner_id": "42",
            "desired_revision": "7",
            "event_count": 4,
            "object_set_hash": object_set_hash([object_id]),
            "project": "longhouse",
            "provider": "codex",
            "environment": "local",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "started_at": "2026-07-12T12:00:00+00:00",
            "hidden_from_default_timeline": False,
            "origin_kind": None,
        }
        lagged = await client.call("search.index.publish.v2", {**base_publish, "object_count": 2})
        assert lagged["projection_lag"] is True
        wrong_set = await client.call(
            "search.index.publish.v2",
            {**base_publish, "object_count": 1, "object_set_hash": hashlib.sha256(b"wrong-set").hexdigest()},
        )
        assert wrong_set["projection_lag"] is True
        assert (await client.call("search.query.v2", _search_params("speed")))["results"] == []
        published = await client.call("search.index.publish.v2", {**base_publish, "object_count": 1})
        assert published["published"] is True
        assert dense_loads == 0
        search = await client.call("search.query.v2", _search_params("speed"))
        assert search["results"][0]["session_id"] == session_id
        assert len(search["results"][0]["source_object_id"]) == 64
        assert search["results"][0]["record_ordinal"] == 0
        assert "speed" in search["results"][0]["content_snippet"]
        assert "content_text" not in search["results"][0]
        context = await client.call(
            "search.context.v2",
            {
                "owner_id": "42",
                "session_id": session_id,
                "generation_id": generation_id,
                "search_event_id": search["results"][0]["search_event_id"],
                "start_order_time_us": None,
                "before_turns": 1,
                "after_turns": 1,
                "max_content_bytes": 1200,
            },
        )
        assert context["evidence_status"] == "complete"
        assert context["total_events"] == 4
        assert [item["role"] for item in context["context"]] == ["user", "assistant"]
        hidden_search = await client.call("search.query.v2", _search_params("hiddenanchor"))
        hidden_context = await client.call(
            "search.context.v2",
            {
                "owner_id": "42",
                "session_id": session_id,
                "generation_id": generation_id,
                "search_event_id": hidden_search["results"][0]["search_event_id"],
                "start_order_time_us": None,
                "before_turns": 0,
                "after_turns": 0,
                "max_content_bytes": 1200,
            },
        )
        assert hidden_context["evidence_status"] == "complete"
        assert [item["content_text"] for item in hidden_context["context"]] == ["visible answer after hidden anchor"]
        filtered = await client.call("search.query.v2", {**_search_params("speed"), "provider": "claude"})
        assert filtered["results"] == []

        with sqlite3.connect(tmp_path / "search.db") as legacy:
            legacy.execute(
                "UPDATE objects SET projection_hash = ? WHERE sid = (SELECT sid FROM sessions WHERE session_id = ?)",
                (hashlib.sha256(b"legacy-hash-including-session-metadata").hexdigest(), session_id),
            )
        replay_at_new_revision = await client.call(
            "search.index.object.v2",
            {
                **index_params,
                "desired_revision": "8",
                "project": "renamed-longhouse",
                "environment": "hosted",
                "cwd": "/workspace/renamed-longhouse",
                "git_repo": "cipher982/renamed-longhouse",
            },
        )
        assert replay_at_new_revision["exact_replay"] is True
        assert replay_at_new_revision["identity_upgraded"] is True
        exact_replay = await client.call(
            "search.index.object.v2",
            {
                **index_params,
                "desired_revision": "8",
                "project": "renamed-longhouse",
                "environment": "hosted",
                "cwd": "/workspace/renamed-longhouse",
                "git_repo": "cipher982/renamed-longhouse",
            },
        )
        assert exact_replay["identity_upgraded"] is False
        with pytest.raises(CatalogRemoteError, match="identity conflicts"):
            await client.call(
                "search.index.object.v2",
                {
                    **index_params,
                    "desired_revision": "8",
                    "records": _records("different payload after identity upgrade"),
                },
            )
        republished = await client.call(
            "search.index.publish.v2",
            {
                **base_publish,
                "desired_revision": "8",
                "object_count": 1,
                "project": "renamed-longhouse",
                "environment": "hosted",
                "cwd": "/workspace/renamed-longhouse",
                "git_repo": "cipher982/renamed-longhouse",
            },
        )
        assert republished["published"] is True
        renamed = await client.call(
            "search.query.v2",
            {**_search_params("speed"), "project": "renamed-longhouse", "environment": "hosted"},
        )
        assert renamed["results"][0]["session_id"] == session_id
        worklog_sessions = await client.call(
            "worklog.day.v2",
            {
                "owner_id": "42",
                "window_start_us": 1_720_780_399_000_000,
                "window_end_us": 1_720_780_401_000_000,
                "include_test": False,
                "section": "sessions",
                "snapshot_id": None,
                "offset": 0,
                "limit": 100,
            },
        )
        assert worklog_sessions["items"][0]["message_count"] == 2
        assert worklog_sessions["items"][0]["day_event_count"] == 2
        assert worklog_sessions["items"][0]["user_messages"] == 1
        assert worklog_sessions["items"][0]["assistant_messages"] == 2
        assert worklog_sessions["items"][0]["is_sidechain"] == 1
        first_worklog_page = await client.call(
            "worklog.day.v2",
            {
                "owner_id": "42",
                "window_start_us": 1_720_780_399_000_000,
                "window_end_us": 1_720_780_401_000_000,
                "include_test": False,
                "section": "events",
                "snapshot_id": worklog_sessions["snapshot_id"],
                "offset": 0,
                "limit": 1,
            },
        )
        assert [event["role"] for event in first_worklog_page["items"]] == ["user"]
        assert first_worklog_page["has_more"] is True

        replacement_id = hashlib.sha256(b"replacement-render-object").hexdigest()
        replacement_params = {
            **index_params,
            "object_id": replacement_id,
            "desired_revision": "9",
            "records": _records("replacement projection"),
        }
        await client.call("search.index.object.v2", replacement_params)
        # The projector lists revision 9's whole set; the original object is
        # not in it, so its membership closes at 9. (The fixture seals each
        # alias as a real render object; reuse speaks in real ids.)
        with sqlite3.connect(f"file:{tmp_path / 'search.db'}?mode=ro", uri=True) as reader:
            sealed_replacement = reader.execute(
                "SELECT object_id FROM objects WHERE sid = (SELECT sid FROM sessions WHERE session_id = ?) AND event_count = 2",
                (session_id,),
            ).fetchone()[0]
        reuse = await client.call(
            "search.index.objects.reuse.v2",
            {
                "session_id": session_id,
                "generation_id": generation_id,
                "desired_revision": "9",
                "object_ids": [sealed_replacement],
                "after_object_id": None,
                "through_end": True,
            },
        )
        assert reuse == {"reused": {sealed_replacement: 2}, "missing": [], "removed": 1}
        # Staging revision 9 must not disturb the fully published revision 8.
        assert len((await client.call("search.query.v2", _search_params("speed")))["results"]) == 1
        assert (await client.call("search.query.v2", _search_params("replacement")))["results"] == []
        replacement_publish = {
            **base_publish,
            "desired_revision": "9",
            "object_set_hash": object_set_hash([replacement_id]),
            "object_count": 1,
            "event_count": 2,
        }
        assert (await client.call("search.index.publish.v2", replacement_publish))["published"] is True

        second_worklog_page = await client.call(
            "worklog.day.v2",
            {
                "owner_id": "42",
                "window_start_us": 1_720_780_399_000_000,
                "window_end_us": 1_720_780_401_000_000,
                "include_test": False,
                "section": "events",
                "snapshot_id": first_worklog_page["snapshot_id"],
                "offset": first_worklog_page["next_offset"],
                "limit": 1,
            },
        )
        assert [event["role"] for event in second_worklog_page["items"]] == ["assistant"]
        assert second_worklog_page["has_more"] is False
        released = await client.call(
            "worklog.snapshot.release.v2",
            {"snapshot_id": worklog_sessions["snapshot_id"], "owner_id": "42"},
        )
        assert released["released"] is True
        assert (await client.call("search.query.v2", _search_params("speed")))["results"] == []
        assert len((await client.call("search.query.v2", _search_params("replacement")))["results"]) == 1
    finally:
        await client.close()
        await daemon.close()
        socket_parent.rmdir()


def test_search_reports_whether_ranking_saw_every_match(tmp_path, monkeypatch):
    """Callers must be able to tell exact ranking from a bounded recent window.

    The interactive lane ranks only the most recent candidates. When the walk
    does not saturate it has seen the whole match set, and the ranking is
    exactly what an unbounded scan would produce. Saying so lets an agent
    distinguish "nothing matched" from "I did not look at everything".
    """

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"ranking-scope").hexdigest()
    records = [
        {**record, "content_text": "recurring needle text", "order_time_us": now_us + index}
        for index, record in enumerate(_records("recurring needle text"))
    ]
    store.index_object(
        session_id=session_id,
        generation_id=generation_id,
        object_id=object_id,
        desired_revision=1,
        provider="codex",
        machine_id="cinder",
        project="longhouse",
        environment="local",
        cwd="/workspace/longhouse",
        git_repo="cipher982/longhouse",
        opaque_source_id="codex/session.jsonl",
        source_epoch=str(uuid4()),
        records=records,
    )
    store.publish_generation(
        session_id=session_id,
        generation_id=generation_id,
        owner_id="42",
        desired_revision=1,
        object_count=1,
        object_set_hash=object_set_hash([object_id]),
        event_count=len(records),
        project="longhouse",
        provider="codex",
        environment="local",
        cwd="/workspace/longhouse",
        git_repo="cipher982/longhouse",
        started_at=datetime.now(UTC).isoformat(),
    )

    def search(*, include_snippets=True):
        return store.search(
            owner_id="42",
            query="needle",
            project=None,
            provider=None,
            environment=None,
            window_start_us=now_us - 60_000_000,
            window_end_us=None,
            limit=1,
            include_snippets=include_snippets,
        )

    try:
        exact = search()
        assert exact["results"], "expected the published needle to match"
        assert exact["ranking_scope"] == "exact"
        assert "candidate_count" not in exact["results"][0], "internal bookkeeping must not leak to callers"
        without_snippets = search(include_snippets=False)
        assert [row["search_event_id"] for row in without_snippets["results"]] == [row["search_event_id"] for row in exact["results"]]
        assert without_snippets["results"][0]["content_snippet"] is None
        assert without_snippets["results"][0]["tool_output_snippet"] is None

        archive = store.search(
            owner_id="42",
            query="needle",
            project=None,
            provider=None,
            environment=None,
            window_start_us=now_us - int(timedelta(days=365).total_seconds() * 1_000_000),
            window_end_us=None,
            limit=1,
            include_snippets=False,
        )
        assert archive["search_scope"] == "published"
        assert archive["ranking_scope"] == "exact"
        assert [row["search_event_id"] for row in archive["results"]] == [row["search_event_id"] for row in exact["results"]]

        # A ceiling below the match count forces the honest bounded answer.
        monkeypatch.setattr("zerg.searchd.store._CANDIDATE_CEILING", 1)
        assert search()["ranking_scope"] == "recent_bounded"
        assert (
            store.search(
                owner_id="42",
                query="needle",
                project=None,
                provider=None,
                environment=None,
                window_start_us=now_us - int(timedelta(days=365).total_seconds() * 1_000_000),
                window_end_us=None,
                limit=1,
                include_snippets=False,
            )["ranking_scope"]
            == "recent_bounded"
        )
    finally:
        connection.close()


def _publish_needle_sessions(store: SearchStore, *, now_us: int, count: int, padding_words: int = 0) -> None:
    """One published session per match, with distinct bm25 scores and times."""

    for index in range(count):
        session_id = str(uuid4())
        generation_id = str(uuid4())
        object_id = hashlib.sha256(f"needle-{index}".encode()).hexdigest()
        padding = [f"pad{index}x{word}" for word in range(padding_words)]
        text = " ".join(["needle"] * (1 + index % 4) + ["filler"] * (index % 7) + padding)
        records = [
            {
                **_records(text)[1],
                "record_ordinal": 0,
                "content_text": text,
                "order_time_us": now_us - index * 1_000_000,
            }
        ]
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="codex",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            opaque_source_id=f"codex/{index}.jsonl",
            source_epoch=str(uuid4()),
            records=records,
        )
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=1,
            project="longhouse",
            provider="codex",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.now(UTC).isoformat(),
        )


@pytest.mark.parametrize("days", [1, 365])
def test_chunked_walk_ranks_exactly_like_one_walk(tmp_path, monkeypatch, days):
    """bm25 is corpus-wide, so the best page of the chunks' best pages is the one-walk page."""

    from zerg.searchd import store as store_module

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    _publish_needle_sessions(store, now_us=now_us, count=23)

    def search():
        return store.search(
            owner_id="42",
            query="needle",
            project=None,
            provider=None,
            environment=None,
            window_start_us=now_us - int(timedelta(days=days).total_seconds() * 1_000_000),
            window_end_us=None,
            limit=5,
            include_snippets=False,
        )

    try:
        monkeypatch.setattr(store_module, "_WALK_FIRST_CHUNK", 100)
        one_walk = search()
        monkeypatch.setattr(store_module, "_WALK_FIRST_CHUNK", 2)
        monkeypatch.setattr(store_module, "_WALK_CHUNK", 3)
        chunked = search()
        assert [(row["search_event_id"], row["rank"]) for row in chunked["results"]] == [
            (row["search_event_id"], row["rank"]) for row in one_walk["results"]
        ]
        assert len(chunked["results"]) == 5
        assert chunked["ranking_scope"] == one_walk["ranking_scope"] == "exact"
        assert chunked["candidates_examined"] == one_walk["candidates_examined"] == 23
        assert "walk_floor" not in chunked["results"][0]
    finally:
        connection.close()


def test_search_page_holds_one_best_hit_per_session(tmp_path):
    """A session that repeats a term must not take the page from other sessions that match."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    _publish_needle_sessions(store, now_us=now_us, count=3)
    chatty_session = str(uuid4())
    chatty_generation = str(uuid4())
    chatty_object = hashlib.sha256(b"chatty").hexdigest()
    chatty = [
        {
            **_records("x")[1],
            "event_id": f"chatty-{index}",
            "record_ordinal": index,
            "content_text": "needle needle needle needle",
            "order_time_us": now_us + index,
        }
        for index in range(8)
    ]
    store.index_object(
        session_id=chatty_session,
        generation_id=chatty_generation,
        object_id=chatty_object,
        desired_revision=1,
        provider="codex",
        machine_id="cinder",
        project="longhouse",
        environment="local",
        cwd="/workspace/longhouse",
        git_repo=None,
        opaque_source_id="codex/chatty.jsonl",
        source_epoch=str(uuid4()),
        records=chatty,
    )
    store.publish_generation(
        session_id=chatty_session,
        generation_id=chatty_generation,
        owner_id="42",
        desired_revision=1,
        object_count=1,
        object_set_hash=object_set_hash([chatty_object]),
        event_count=len(chatty),
        project="longhouse",
        provider="codex",
        environment="local",
        cwd="/workspace/longhouse",
        git_repo=None,
        started_at=datetime.now(UTC).isoformat(),
    )
    try:
        for window_start_us in (None, now_us - 86_400_000_000):
            page = store.search(**{**_search_params("needle"), "window_start_us": window_start_us, "limit": 4, "include_snippets": False})
            sessions = [row["session_id"] for row in page["results"]]
            assert len(sessions) == len(set(sessions)) == 4, sessions
            assert sessions[0] == chatty_session
    finally:
        connection.close()


def test_walk_stops_at_its_share_of_the_deadline_and_says_so(tmp_path, monkeypatch):
    """A slow walk costs candidates, never the lane: it stops between chunks and reports recent_bounded."""

    from zerg.searchd import store as store_module

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    _publish_needle_sessions(store, now_us=now_us, count=10)
    monkeypatch.setattr(store_module, "_WALK_FIRST_CHUNK", 4)
    try:
        result = store.search(
            owner_id="42",
            query="needle",
            project=None,
            provider=None,
            environment=None,
            window_start_us=None,
            window_end_us=None,
            limit=3,
            include_snippets=False,
            deadline_ns=time.monotonic_ns(),
        )
        assert result["walk_stop"] == "deadline"
        assert result["ranking_scope"] == "recent_bounded"
        assert result["candidates_examined"] == 4
        assert len(result["results"]) == 3
    finally:
        connection.close()


@pytest.mark.parametrize("committed_branch", [None, "root", "primary", "subagent"])
def test_searchd_partial_prose_remains_searchable_without_counting_as_a_reply(tmp_path, committed_branch):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"cursor-partial-prose").hexdigest()
    now = datetime.now(UTC)
    now_us = int(now.timestamp() * 1_000_000)
    rows = [
        ("prompt", "user", committed_branch),
        ("failed", "assistant", "abandoned"),
        ("thinking", "assistant", "reasoning"),
        ("reply", "assistant", committed_branch),
    ]
    records = [
        {
            "event_id": event_id,
            "record_ordinal": ordinal,
            "order_time_us": now_us + ordinal,
            "source_position": ordinal,
            "event_subordinal": 0,
            "role": role,
            "content_text": f"partialproof {event_id}",
            "interaction_kind": "durable_user_message" if role == "user" else None,
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": branch_kind,
        }
        for ordinal, (event_id, role, branch_kind) in enumerate(rows)
    ]
    publication = {
        "session_id": session_id,
        "generation_id": generation_id,
        "owner_id": "42",
        "desired_revision": 1,
        "object_count": 1,
        "object_set_hash": object_set_hash([object_id]),
        "event_count": len(records),
        "project": "longhouse",
        "provider": "cursor",
        "environment": "local",
        "cwd": "/workspace/longhouse",
        "git_repo": None,
        "started_at": now.isoformat(),
    }
    try:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="cursor",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo=None,
            opaque_source_id="cursor/session",
            source_epoch=str(uuid4()),
            records=records,
        )
        publication["object_set_hash"] = object_set_hash([object_id])
        store.publish_generation(**publication)
        # A page holds one hit per session, so each event is found by its own term.
        results = [row for event_id, _, _ in rows for row in store.search(**_search_params(f"partialproof {event_id}"))["results"]]
        assert [row["event_id"] for row in results] == ["prompt", "failed", "thinking", "reply"]
        assert {(row["assistant_messages"], row["is_sidechain"]) for row in results} == {(1, int(committed_branch == "subagent"))}

        # Historical publications can be refreshed without re-ingesting raw
        # records or discarding the derived corpus and its embeddings.
        connection.execute("UPDATE sessions SET assistant_messages = 3, is_sidechain = 1 WHERE session_id = ?", (session_id,))
        connection.commit()
        store.publish_generation(**publication)
        repaired = store.search(**_search_params("partialproof"))["results"]
        assert {(row["assistant_messages"], row["is_sidechain"]) for row in repaired} == {(1, int(committed_branch == "subagent"))}
    finally:
        connection.close()


def test_searchd_semantic_projection_hides_claude_control_from_search_and_counts(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"claude-semantic-projection").hexdigest()
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    records = [
        {
            "event_id": "command",
            "record_ordinal": 0,
            "order_time_us": now_us,
            "source_position": 0,
            "event_subordinal": 0,
            "role": "user",
            "content_text": "<command-name>/effort</command-name><command-args>high</command-args>",
            "interaction_kind": "local_control",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        },
        {
            "event_id": "prompt",
            "record_ordinal": 1,
            "order_time_us": now_us + 1,
            "source_position": 1,
            "event_subordinal": 0,
            "role": "user",
            "content_text": "Build the semantic title projection",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        },
        {
            "event_id": "task-notification",
            "record_ordinal": 2,
            "order_time_us": now_us + 2,
            "source_position": 2,
            "event_subordinal": 0,
            "role": "system",
            "content_text": 'Background command "Run the checks" completed (exit code 0)',
            "interaction_kind": "provider_notification",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        },
    ]
    try:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="claude",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            opaque_source_id="claude/session.jsonl",
            source_epoch=str(uuid4()),
            records=records,
        )
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=len(records),
            project="longhouse",
            provider="claude",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.now(UTC).isoformat(),
        )
        aggregate = connection.execute("SELECT user_messages FROM sessions WHERE session_id = ?", (session_id,)).fetchone()
        assert aggregate[0] == 1
        command_results = store.search(
            owner_id="42",
            query="effort",
            project=None,
            provider=None,
            environment=None,
            window_start_us=None,
            window_end_us=None,
            limit=10,
        )
        prompt_results = store.search(
            owner_id="42",
            query="semantic title projection",
            project=None,
            provider=None,
            environment=None,
            window_start_us=None,
            window_end_us=None,
            limit=10,
        )
        notification_results = store.search(
            owner_id="42",
            query="background command",
            project=None,
            provider=None,
            environment=None,
            window_start_us=None,
            window_end_us=None,
            limit=10,
        )
        assert command_results["results"] == []
        assert [row["event_id"] for row in prompt_results["results"]] == ["prompt"]
        assert notification_results["results"] == []
        assert (
            connection.execute(
                "SELECT COUNT(*) FROM events e JOIN sessions s ON s.sid = e.sid WHERE s.session_id = ?", (session_id,)
            ).fetchone()[0]
            == 3
        )
    finally:
        connection.close()


def test_searchd_provider_system_filter_preserves_legacy_null_kind_rows(tmp_path):
    connection = open_search_database(tmp_path / "search-null-kind.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"legacy-null-kind-search").hexdigest()
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    records = [
        {
            "event_id": "legacy-user",
            "record_ordinal": 0,
            "order_time_us": now_us,
            "source_position": 0,
            "event_subordinal": 0,
            "role": "user",
            "interaction_kind": None,
            "content_text": "legacy null user needle",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        },
        {
            "event_id": "legacy-assistant",
            "record_ordinal": 1,
            "order_time_us": now_us + 1,
            "source_position": 1,
            "event_subordinal": 0,
            "role": "assistant",
            "interaction_kind": None,
            "content_text": "legacy null assistant needle",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        },
    ]
    try:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="codex",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            opaque_source_id="codex/session.jsonl",
            source_epoch=str(uuid4()),
            records=records,
        )
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=len(records),
            project="longhouse",
            provider="codex",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.now(UTC).isoformat(),
        )
        for query, event_id in (
            ("legacy null user", "legacy-user"),
            ("legacy null assistant", "legacy-assistant"),
        ):
            result = store.search(
                owner_id="42",
                query=query,
                project=None,
                provider=None,
                environment=None,
                window_start_us=None,
                window_end_us=None,
                limit=10,
            )
            assert [row["event_id"] for row in result["results"]] == [event_id]
    finally:
        connection.close()


def test_searchd_replays_late_semantic_correction_without_identity_conflict(tmp_path):
    connection = open_search_database(tmp_path / "search-semantic-repair.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"claude-late-semantic-repair").hexdigest()
    source_epoch = str(uuid4())
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    initial_records = [
        {
            "event_id": "command",
            "record_ordinal": 0,
            "order_time_us": now_us,
            "source_position": 0,
            "event_subordinal": 0,
            "role": "user",
            "content_text": "<command-name>/effort</command-name>",
            "interaction_kind": "durable_user_message",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        }
    ]
    corrected_records = [{**initial_records[0], "interaction_kind": "local_control"}]

    def index_and_publish(records: list[dict], revision: int) -> None:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=revision,
            provider="claude",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            opaque_source_id="claude/session.jsonl",
            source_epoch=source_epoch,
            records=records,
        )
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=revision,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=1,
            project="longhouse",
            provider="claude",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.now(UTC).isoformat(),
        )

    try:
        index_and_publish(initial_records, 1)
        assert store.search(**_search_params("effort"))["results"]
        assert connection.execute("SELECT user_messages FROM sessions WHERE session_id = ?", (session_id,)).fetchone()[0] == 1

        index_and_publish(corrected_records, 2)
        assert store.search(**_search_params("effort"))["results"] == []
        assert connection.execute("SELECT user_messages FROM sessions WHERE session_id = ?", (session_id,)).fetchone()[0] == 0
        assert (
            connection.execute(
                "SELECT COUNT(*) FROM events e JOIN sessions s ON s.sid = e.sid WHERE s.session_id = ?", (session_id,)
            ).fetchone()[0]
            == 1
        )
    finally:
        connection.close()


def test_searchd_searches_only_published_events_at_any_age(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)

    def publish(*, session_id: str, generation_id: str, object_id: str, revision: int, text: str, order_time_us: int):
        source_epoch = str(uuid4())
        records = [
            {
                **record,
                "content_text": text if index == 0 else record["content_text"],
                "order_time_us": order_time_us + index,
            }
            for index, record in enumerate(_records(text))
        ]
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=revision,
            provider="codex",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            opaque_source_id="codex/session.jsonl",
            source_epoch=source_epoch,
            records=records,
        )
        return store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=revision,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=len(records),
            project="longhouse",
            provider="codex",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.now(UTC).isoformat(),
        )

    def search(query: str, *, window_start_us: int):
        return store.search(
            owner_id="42",
            query=query,
            project=None,
            provider=None,
            environment=None,
            window_start_us=window_start_us,
            window_end_us=None,
            limit=10,
        )

    session_id = str(uuid4())
    first_generation = str(uuid4())
    first_object = hashlib.sha256(b"published-recent").hexdigest()
    assert (
        publish(
            session_id=session_id,
            generation_id=first_generation,
            object_id=first_object,
            revision=1,
            text="published recent recall needle",
            order_time_us=now_us,
        )["published"]
        is True
    )
    recent = search("published recent recall needle", window_start_us=now_us - 60_000_000)
    assert recent["search_scope"] == "published"
    assert [row["session_id"] for row in recent["results"]] == [session_id]
    assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'published'").fetchone()[0] == 1
    normal_window = search(
        "published recent recall needle",
        window_start_us=int((datetime.now(UTC) - timedelta(days=90)).timestamp() * 1_000_000),
    )
    assert normal_window["search_scope"] == "published"
    assert [row["session_id"] for row in normal_window["results"]] == [session_id]

    staged_object = hashlib.sha256(b"staged-replacement").hexdigest()
    staged_generation = str(uuid4())
    store.index_object(
        session_id=session_id,
        generation_id=staged_generation,
        object_id=staged_object,
        desired_revision=2,
        provider="codex",
        machine_id="cinder",
        project="longhouse",
        environment="local",
        cwd="/workspace/longhouse",
        git_repo="cipher982/longhouse",
        opaque_source_id="codex/session.jsonl",
        source_epoch=str(uuid4()),
        records=[
            {**record, "content_text": "staged replacement needle", "order_time_us": now_us + index}
            for index, record in enumerate(_records("staged"))
        ],
    )
    assert search("staged replacement needle", window_start_us=now_us - 60_000_000)["results"] == []

    assert (
        store.publish_generation(
            session_id=session_id,
            generation_id=staged_generation,
            owner_id="42",
            desired_revision=2,
            object_count=1,
            object_set_hash=object_set_hash([staged_object]),
            event_count=2,
            project="longhouse",
            provider="codex",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.now(UTC).isoformat(),
        )["published"]
        is True
    )
    assert search("published recent recall needle", window_start_us=now_us - 60_000_000)["results"] == []
    assert {row["session_id"] for row in search("staged replacement needle", window_start_us=now_us - 60_000_000)["results"]} == {
        session_id
    }
    # The superseded generation's events and postings left with its objects.
    assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'published'").fetchone()[0] == 0
    assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'staged'").fetchone()[0] == 2
    assert connection.execute("SELECT COUNT(*) FROM events").fetchone()[0] == 2
    assert connection.execute("SELECT COUNT(*) FROM objects").fetchone()[0] == 1

    archived_session = str(uuid4())
    archived_generation = str(uuid4())
    archived_object = hashlib.sha256(b"archived-recall").hexdigest()
    old_us = int((datetime.now(UTC) - timedelta(days=100)).timestamp() * 1_000_000)
    assert (
        publish(
            session_id=archived_session,
            generation_id=archived_generation,
            object_id=archived_object,
            revision=1,
            text="archived recall needle",
            order_time_us=old_us,
        )["published"]
        is True
    )
    # Age does not change which index answers: a 100-day-old event is in the
    # same walk, found by an unbounded or a wide window, and not by a recent one.
    archive = search("archived recall needle", window_start_us=old_us - 60_000_000)
    assert archive["search_scope"] == "published"
    assert [row["session_id"] for row in archive["results"]] == [archived_session]
    assert search("archived recall needle", window_start_us=None)["results"]
    assert search("archived recall needle", window_start_us=now_us - 60_000_000)["results"] == []
    assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'archived'").fetchone()[0] == 1
    # Startup maintenance deletes nothing: there is no retention sweep.
    store.startup_maintenance()
    assert search("archived recall needle", window_start_us=old_us - 60_000_000)["results"]
    assert search("staged replacement needle", window_start_us=now_us - 60_000_000)["results"]


def test_searchd_upgrades_legacy_empty_object_for_same_subject_only(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"empty-render-object").hexdigest()
    source_epoch = str(uuid4())
    params = {
        "session_id": session_id,
        "generation_id": generation_id,
        "object_id": object_id,
        "desired_revision": 1,
        "provider": "claude",
        "machine_id": "cinder",
        "project": "longhouse",
        "environment": "local",
        "cwd": "/workspace/longhouse",
        "git_repo": "cipher982/longhouse",
        "opaque_source_id": "claude/session.jsonl",
        "source_epoch": source_epoch,
        "records": [],
    }
    try:
        assert store.index_object(**params)["created"] is True
        connection.execute("UPDATE objects SET projection_hash = ?", (hashlib.sha256(b"legacy-empty-object-hash").hexdigest(),))
        upgraded = store.index_object(**{**params, "desired_revision": 2, "project": "renamed-longhouse"})
        assert upgraded["identity_upgraded"] is True
        assert store.index_object(**{**params, "desired_revision": 2})["identity_upgraded"] is False
        with pytest.raises(ValueError, match="identity conflicts"):
            store.index_object(**{**params, "session_id": str(uuid4()), "desired_revision": 3})
    finally:
        connection.close()


def test_reclassify_origin_flips_hidden_with_one_session_row_write(tmp_path):
    """Visibility lives on the session row, so reclassifying writes sessions and no event row."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = str(uuid4())
    source_epoch = str(uuid4())
    records = [{**record, "order_time_us": now_us + index} for index, record in enumerate(_records("indexed answer"))]
    try:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="claude",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            opaque_source_id="claude/session.jsonl",
            source_epoch=source_epoch,
            records=records,
        )
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=len(records),
            project="longhouse",
            provider="claude",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.now(UTC).isoformat(),
        )

        def search(include_origin_hidden: bool):
            return store.search(
                owner_id="42",
                query="answer",
                project=None,
                provider=None,
                environment=None,
                window_start_us=now_us - 60_000_000,
                window_end_us=None,
                limit=10,
                include_origin_hidden=include_origin_hidden,
            )

        assert session_id in [row["session_id"] for row in search(False)["results"]]
        assert session_id in [row["session_id"] for row in search(True)["results"]]

        written: list[str] = []
        connection.set_trace_callback(
            lambda sql: written.append(sql) if sql.lstrip().upper().startswith(("UPDATE", "INSERT", "DELETE")) else None
        )
        result = store.reclassify_session_origin(
            session_id=session_id,
            origin_kind="hatch_automation",
            observed_at=datetime.now(UTC).isoformat(),
        )
        connection.set_trace_callback(None)
        assert written and all(statement.lstrip().upper().startswith("UPDATE SESSIONS") for statement in written), written
        assert result["reclassified"] is True
        assert result["rows_changed"] >= 1
        assert session_id not in [row["session_id"] for row in search(False)["results"]]
        assert session_id in [row["session_id"] for row in search(True)["results"]]

        index_row = connection.execute(
            "SELECT hidden_from_default_timeline, origin_kind FROM sessions WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        assert index_row["hidden_from_default_timeline"] == 1
        assert index_row["origin_kind"] == "hatch_automation"

        # Idempotent: a second flip changes nothing more.
        again = store.reclassify_session_origin(session_id=session_id, origin_kind="hatch_automation")
        assert again["reclassified"] is True
        assert again["rows_changed"] == 0
    finally:
        connection.close()


def test_reclassify_origin_clears_test_scope_visibility(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    try:
        _publish_visibility_fixture(
            store,
            session_id=session_id,
            environment="test",
            hidden=True,
            test_scope_visible=True,
            order_time_us=now_us,
        )
        assert [row["session_id"] for row in store.search(**_search_params("scope needle"), include_test=True)["results"]] == [session_id]

        result = store.reclassify_session_origin(
            session_id=session_id,
            origin_kind="hatch_automation",
            source_commit_seq=10,
        )
        assert result["reclassified"] is True
        assert store.search(**_search_params("scope needle"), include_test=True)["results"] == []
        index_row = connection.execute(
            "SELECT hidden_from_default_timeline, test_scope_visible, source_commit_seq FROM sessions WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        assert tuple(index_row) == (1, 0, 10)
    finally:
        connection.close()


def test_stale_origin_reclassification_cannot_override_newer_visibility(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    try:
        _publish_visibility_fixture(
            store,
            session_id=session_id,
            environment="local",
            hidden=False,
            test_scope_visible=False,
            order_time_us=now_us,
            source_commit_seq=20,
        )
        stale = store.reclassify_session_origin(
            session_id=session_id,
            origin_kind="hatch_automation",
            source_commit_seq=10,
        )
        assert stale["reclassified"] is False
        assert stale["stale_source_commit_seq"] is True
        assert stale["rows_changed"] == 0
        index_row = connection.execute(
            "SELECT hidden_from_default_timeline, test_scope_visible, origin_kind, source_commit_seq FROM sessions WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        assert tuple(index_row) == (0, 0, None, 20)
        assert [row["session_id"] for row in store.search(**_search_params("scope needle"))["results"]] == [session_id]
    finally:
        connection.close()


def test_reclassify_origin_rejects_unknown_kind(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    try:
        result = store.reclassify_session_origin(session_id=str(uuid4()), origin_kind="human")
        assert result["invalid_origin_kind"] is True
        assert result["reclassified"] is False
    finally:
        connection.close()


def test_visibility_reconcile_ignores_stale_source_commit_sequence(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    try:
        connection.execute(
            """
            INSERT INTO sessions (
                session_id, generation_id, owner_id, desired_revision, indexed_through,
                object_count, object_set_hash, event_count, user_messages,
                assistant_messages, tool_calls, is_sidechain, project, provider,
                environment, started_at, published_at, source_commit_seq
            ) VALUES (?, 'generation', '42', 1, 1, 1, 'hash', 1, 1, 0, 0, 0,
                      'longhouse', 'codex', 'local', '2026-01-01T00:00:00Z',
                      '2026-01-01T00:00:00Z', 0)
            """,
            (session_id,),
        )
        store.reconcile_session_visibility(
            session_id=session_id,
            system_hidden=True,
            test_scope_visible=False,
            user_hidden_from_timeline=False,
            source_commit_seq=10,
        )
        stale = store.reconcile_session_visibility(
            session_id=session_id,
            system_hidden=False,
            test_scope_visible=False,
            user_hidden_from_timeline=False,
            source_commit_seq=9,
        )
        row = connection.execute(
            "SELECT hidden_from_default_timeline, source_commit_seq FROM sessions WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        assert stale["rows_changed"] == 0
        assert tuple(row) == (1, 10)

        fresh = store.reconcile_session_visibility(
            session_id=session_id,
            system_hidden=False,
            test_scope_visible=False,
            user_hidden_from_timeline=False,
            source_commit_seq=11,
        )
        row = connection.execute(
            "SELECT hidden_from_default_timeline, source_commit_seq FROM sessions WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        assert fresh["rows_changed"] == 1
        assert tuple(row) == (0, 11)
    finally:
        connection.close()


def test_delayed_publish_preserves_newer_reconciled_visibility(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    try:
        _publish_visibility_fixture(
            store,
            session_id=session_id,
            environment="test",
            hidden=True,
            test_scope_visible=True,
            order_time_us=now_us,
            source_commit_seq=5,
        )
        store.reconcile_session_visibility(
            session_id=session_id,
            system_hidden=True,
            test_scope_visible=False,
            user_hidden_from_timeline=False,
            source_commit_seq=10,
        )
        row = connection.execute("SELECT * FROM sessions WHERE session_id = ?", (session_id,)).fetchone()

        delayed = store.publish_generation(
            session_id=session_id,
            generation_id=str(row["generation_id"]),
            owner_id="42",
            desired_revision=int(row["desired_revision"]),
            object_count=int(row["object_count"]),
            object_set_hash=str(row["object_set_hash"]),
            event_count=int(row["event_count"]),
            project="longhouse",
            provider="codex",
            environment="test",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=str(row["started_at"]),
            hidden_from_default_timeline=True,
            test_scope_visible=True,
            source_commit_seq=5,
        )
        assert delayed["published"] is True
        index_row = connection.execute(
            "SELECT hidden_from_default_timeline, test_scope_visible, source_commit_seq FROM sessions WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        assert tuple(index_row) == (1, 0, 10)
        assert store.search(**_search_params("scope needle"), include_test=True)["results"] == []
    finally:
        connection.close()


def test_publish_maintenance_refreshes_statistics_recorded_on_an_empty_store(tmp_path):
    """A rebuild must not keep the empty-store statistic that makes FTS5 merges scan the index."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    store.startup_maintenance()

    def events_fts_data_rows() -> int:
        # SQLite before 3.46 does not create sqlite_stat1 from PRAGMA optimize on an empty store.
        if not connection.execute("SELECT 1 FROM sqlite_schema WHERE name = 'sqlite_stat1'").fetchone():
            return 0
        row = connection.execute("SELECT stat FROM sqlite_stat1 WHERE tbl = 'events_fts_data'").fetchone()
        return int(str(row[0]).split()[0]) if row else 0

    assert events_fts_data_rows() <= 2
    for batch in range(40):
        connection.execute("BEGIN")
        for offset in range(120):
            rowid = batch * 120 + offset + 1
            connection.execute(
                "INSERT INTO events_fts(rowid, content_text, tool_output_text) VALUES (?, ?, ?)",
                (rowid, f"turn {rowid} about topic{rowid % 97} and more words", None),
            )
        connection.execute("COMMIT")

    store._maintain_after_publish()

    assert events_fts_data_rows() > 2


def test_fts_indexes_tool_input_text_and_prunes_provider_system_rows():
    from zerg.searchd.store import _fts_tool_text
    from zerg.searchd.store import _is_fts_indexable_event

    assert _is_fts_indexable_event(role="system", interaction_kind="provider_system", title_eligible=False) is False
    assert _is_fts_indexable_event(role="system", interaction_kind="compaction_boundary", title_eligible=False) is False
    assert _is_fts_indexable_event(role="user", interaction_kind="provider_system", title_eligible=False) is False
    assert _is_fts_indexable_event(role="assistant", interaction_kind="durable_assistant_message", title_eligible=False) is True
    assert _is_fts_indexable_event(role="tool", interaction_kind="provider_system", title_eligible=False) is True

    combined = _fts_tool_text('search-hub sources "Exa 3.0"', "x" * 20_000)
    assert combined is not None
    assert combined.startswith('search-hub sources "Exa 3.0"\n')
    assert len(combined.encode("utf-8")) <= 8_192 + 64


def test_searchd_excludes_compaction_boundary_from_search_worklog_and_user_counts(tmp_path):
    connection = open_search_database(tmp_path / "search-compaction.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = hashlib.sha256(b"compaction-boundary-search").hexdigest()
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    records = [
        {
            "event_id": "prompt-visible",
            "record_ordinal": 0,
            "order_time_us": now_us,
            "source_position": 0,
            "event_subordinal": 0,
            "role": "user",
            "content_text": "Investigate distinct needle alpha prompt",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        },
        {
            "event_id": "compaction-system",
            "record_ordinal": 1,
            "order_time_us": now_us + 1,
            "source_position": 1,
            "event_subordinal": 0,
            "role": "system",
            "interaction_kind": "compaction_boundary",
            "content_text": "Conversation compacted phantomtoken99",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        },
        {
            "event_id": "compaction-user-shaped",
            "record_ordinal": 2,
            "order_time_us": now_us + 2,
            "source_position": 2,
            "event_subordinal": 0,
            "role": "user",
            "interaction_kind": "compaction_boundary",
            "content_text": "Compact phantomuser88 notice",
            "tool_name": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
        },
    ]
    try:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=1,
            provider="claude",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            opaque_source_id="claude/compaction.jsonl",
            source_epoch=str(uuid4()),
            records=records,
        )
        store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash([object_id]),
            event_count=len(records),
            project="longhouse",
            provider="claude",
            environment="local",
            cwd="/workspace/longhouse",
            git_repo="cipher982/longhouse",
            started_at=datetime.now(UTC).isoformat(),
        )

        # Positive: real user prompt is searchable and counted.
        aggregate = connection.execute(
            "SELECT user_messages FROM sessions WHERE session_id = ?",
            (session_id,),
        ).fetchone()
        assert aggregate[0] == 1

        positive = store.search(
            owner_id="42",
            query="alpha",
            project=None,
            provider=None,
            environment=None,
            window_start_us=None,
            window_end_us=None,
            limit=10,
        )
        assert [row["event_id"] for row in positive["results"]] == ["prompt-visible"]

        # Negative: compaction boundary rows never leak into FTS search or worklog turns.
        for phantom_query in ("phantomtoken99", "phantomuser88"):
            negative = store.search(
                owner_id="42",
                query=phantom_query,
                project=None,
                provider=None,
                environment=None,
                window_start_us=None,
                window_end_us=None,
                limit=10,
            )
            assert negative["results"] == []

        worklog_page = store.worklog_day(
            owner_id="42",
            window_start_us=now_us - 1_000,
            window_end_us=now_us + 10_000,
            include_test=True,
            section="sessions",
            snapshot_id=None,
            offset=0,
            limit=10,
        )
        snapshot = store._worklog_snapshots[worklog_page["snapshot_id"]]
        assert [row["session_id"] for row in snapshot.sessions] == [session_id]
        assert snapshot.sessions[0]["message_count"] == 1
        assert [row["content_text"] for row in snapshot.events] == ["Investigate distinct needle alpha prompt"]
    finally:
        connection.close()


def test_user_hidden_and_deleted_sessions_leave_search_and_worklog(tmp_path):
    """Archived, snoozed and deleted sessions are session-row flags that every event query honours."""

    connection = open_search_database(tmp_path / "search.db")
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    sessions = {state: str(uuid4()) for state in ("active", "archived", "deleted")}
    try:
        store = SearchStore(connection)
        for index, session_id in enumerate(sessions.values()):
            _publish_visibility_fixture(
                store,
                session_id=session_id,
                environment="local",
                hidden=False,
                test_scope_visible=False,
                order_time_us=now_us + index * 10,
                source_commit_seq=index + 1,
            )
        assert {row["session_id"] for row in store.search(**_search_params("scope needle"))["results"]} == set(sessions.values())
        store.reconcile_session_visibility(
            session_id=sessions["archived"],
            system_hidden=False,
            test_scope_visible=False,
            user_hidden_from_timeline=True,
            source_commit_seq=10,
        )
        connection.execute("UPDATE sessions SET tombstoned = 1 WHERE session_id = ?", (sessions["deleted"],))
        hits = store.search(**_search_params("scope needle"))
        assert [row["session_id"] for row in hits["results"]] == [sessions["active"]]
        worklog = store._worklog_sessions(
            owner_id="42", window_start_us=now_us - 1, window_end_us=now_us + 100, include_test=True, cursor=None, limit=10
        )
        assert [row["session_id"] for row in worklog["items"]] == [sessions["active"]]
    finally:
        connection.close()


def test_reclassifying_an_indexed_object_updates_its_events_in_place(tmp_path):
    """A replayed object whose records changed class must change its event and postings.

    The replay itself corrects an event that is already there and leaves
    unchanged events alone; the event keeps its key.
    """

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
    records = [{**record, "order_time_us": now_us + index} for index, record in enumerate(_records("reclassify needle"))]
    records[0] = {**records[0], "interaction_kind": "provider_notification"}
    params = {
        "session_id": session_id,
        "generation_id": generation_id,
        "object_id": "reclassified-object",
        "provider": "codex",
        "machine_id": "cinder",
        "project": "longhouse",
        "environment": "production",
        "cwd": "/workspace/longhouse",
        "git_repo": "cipher982/longhouse",
        "opaque_source_id": "codex/reclassify.jsonl",
        "source_epoch": str(uuid4()),
        "records": records,
    }
    publication = {
        "session_id": session_id,
        "generation_id": generation_id,
        "owner_id": "42",
        "object_count": 1,
        "event_count": len(records),
        "project": "longhouse",
        "provider": "codex",
        "environment": "production",
        "cwd": "/workspace/longhouse",
        "git_repo": "cipher982/longhouse",
        "started_at": datetime.now(UTC).isoformat(),
    }
    try:
        store.index_object(**params, desired_revision=1)
        # The fixture seals the alias as a real render object on first index.
        publication["object_set_hash"] = object_set_hash(["reclassified-object"])
        assert store.publish_generation(**publication, desired_revision=1)["published"] is True
        assert store.search(**_search_params("reclassify"))["results"] == []
        assert store.search(**{**_search_params("reclassify"), "window_start_us": now_us - 86_400_000_000})["results"] == []
        keys_before = [row[0] for row in connection.execute("SELECT key FROM events ORDER BY record_ordinal")]
        assert store.index_object(**{**params, "records": _records_with_kind(records, "durable_user_message")}, desired_revision=2)[
            "exact_replay"
        ]
        assert store.publish_generation(**publication, desired_revision=2)["published"] is True
        kinds = connection.execute("SELECT interaction_kind FROM events ORDER BY record_ordinal").fetchall()
        assert [row[0] for row in kinds] == ["durable_user_message", "provider_system"]
        assert [row[0] for row in connection.execute("SELECT key FROM events ORDER BY record_ordinal")] == keys_before
        hits = store.search(**_search_params("reclassify"))["results"]
        assert [(hit["session_id"], hit["record_ordinal"]) for hit in hits] == [(session_id, 0)]
        recent = store.search(**{**_search_params("reclassify"), "window_start_us": now_us - 86_400_000_000})
        assert recent["search_scope"] == "published"
        assert [(hit["session_id"], hit["record_ordinal"]) for hit in recent["results"]] == [(session_id, 0)]
    finally:
        connection.close()


def _records_with_kind(records: list[dict], kind: str) -> list[dict]:
    return [{**records[0], "interaction_kind": kind}, *records[1:]]


def test_a_full_fts_merge_waits_until_the_small_segments_are_worth_rewriting_the_big_one():
    from zerg.searchd.server import fts_full_merge_due

    # david010, 2026-12-10: one 852,266-page segment and 16 segments of 250 pages in all.
    assert not fts_full_merge_due({"segments": 17, "leaf_pages": 852_516, "largest_leaf_pages": 852_266})
    assert fts_full_merge_due({"segments": 17, "leaf_pages": 1_100_000, "largest_leaf_pages": 852_266})
    # Many similar segments (a fresh rebuild) still merge fully.
    assert fts_full_merge_due({"segments": 20, "leaf_pages": 2_000, "largest_leaf_pages": 100})


def test_bounded_fts_merge_reaches_one_segment_and_keeps_the_ranking(tmp_path):
    """Slices of a segment merge must end in one segment with the same search page,
    and a merge cut off part way must read as in progress so the next run resumes it."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    now_us = int(datetime.now(UTC).timestamp() * 1_000_000)

    def segids() -> int:
        return connection.execute("SELECT COUNT(DISTINCT segid) FROM events_fts_idx").fetchone()[0]

    try:
        # Small pages and distinct padding words make each segment span many
        # leaf pages, so a one-page slice leaves the merge part done.
        connection.execute("INSERT INTO events_fts(events_fts, rank) VALUES('automerge', 0)")
        connection.execute("INSERT INTO events_fts(events_fts, rank) VALUES('pgsz', 64)")
        _publish_needle_sessions(store, now_us=now_us, count=12, padding_words=200)
        structure = store.fts_structure(table="events_fts")
        assert (structure["segments"], structure["merging"]) == (segids(), False)
        assert structure["segments"] > 1
        assert 0 < structure["largest_leaf_pages"] < structure["leaf_pages"]
        params = {**_search_params("needle"), "limit": 5, "include_snippets": False}
        before = [(row["search_event_id"], row["rank"]) for row in store.search(**params)["results"]]
        assert not store.merge_fts_step(table="events_fts", pages=1, start=True)["done"]
        assert store.fts_structure(table="events_fts")["merging"] is True
        slices = 1
        while not store.merge_fts_step(table="events_fts", pages=1, start=False)["done"]:
            slices += 1
            assert slices < 1000
        assert slices >= 2
        merged = store.fts_structure(table="events_fts")
        assert (merged["segments"], merged["merging"]) == (1, False)
        assert merged["largest_leaf_pages"] == merged["leaf_pages"] > 0
        assert segids() == 1
        after = [(row["search_event_id"], round(row["rank"], 9)) for row in store.search(**params)["results"]]
        assert after == [(event_id, round(rank, 9)) for event_id, rank in before]
        with pytest.raises(ValueError):
            store.merge_fts_step(table="events; DROP TABLE events", pages=1, start=True)
        with pytest.raises(ValueError):
            store.fts_structure(table="events")
    finally:
        connection.close()


def _counting_records(base_us: int, prefix: str) -> list[dict]:
    def row(ordinal: int, role: str, kind: str, *, tool: str | None = None, branch: str | None = None) -> dict:
        return {
            "event_id": str(uuid5(NAMESPACE_URL, f"{prefix}-{ordinal}")),
            "record_ordinal": ordinal,
            "order_time_us": base_us + ordinal,
            "source_position": ordinal,
            "event_subordinal": 0,
            "role": role,
            "interaction_kind": kind,
            "content_text": f"{prefix} words {ordinal}",
            "tool_name": tool,
            "tool_output_text": "output" if tool else None,
            "tool_call_id": f"call-{ordinal}" if tool else None,
            "thread_id": "thread",
            "branch_kind": branch,
        }

    return [
        row(0, "user", "durable_user_message"),
        row(1, "assistant", "durable_assistant_message"),
        row(2, "assistant", "provider_tool_call", tool="Bash"),
        row(3, "assistant", "durable_assistant_message", branch="abandoned"),
        row(4, "assistant", "durable_assistant_message", branch="subagent-x"),
        row(5, "user", "provider_system"),
    ]


def test_published_counts_from_stored_object_counts_match_a_full_event_scan(tmp_path):
    """Publication sums per-object counts; the totals must equal the old scan of every event."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id, generation_id = str(uuid4()), str(uuid4())
    object_ids = [hashlib.sha256(f"count-{index}".encode()).hexdigest() for index in range(3)]
    epoch = str(uuid4())

    def index(object_id: str, ordinal_base: int, revision: int) -> None:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            desired_revision=revision,
            provider="claude",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/w",
            git_repo="r",
            opaque_source_id="claude/s.jsonl",
            source_epoch=epoch,
            records=_counting_records(1_765_000_000_000_000 + ordinal_base * 100, object_id[:8]),
        )

    def publish(revision: int, members: list[str]) -> dict:
        result = store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=revision,
            object_count=len(members),
            object_set_hash=object_set_hash(members),
            event_count=6 * len(members),
            project="longhouse",
            provider="claude",
            environment="local",
            cwd="/w",
            git_repo="r",
            started_at=datetime.now(UTC).isoformat(),
        )
        assert result["published"] is True
        return dict(
            connection.execute(
                "SELECT user_messages, assistant_messages, tool_calls, is_sidechain FROM sessions WHERE session_id = ?",
                (session_id,),
            ).fetchone()
        )

    def full_scan() -> dict:
        row = connection.execute(
            f"SELECT {_EVENT_COUNTS_SQL} FROM events e JOIN sessions s ON s.sid = e.sid WHERE s.session_id = ?",
            (session_id,),
        ).fetchone()
        return dict(row)

    try:
        index(object_ids[0], 0, 1)
        index(object_ids[1], 1, 1)
        first = publish(1, sorted(object_ids[:2]))
        assert first == full_scan()
        assert first["user_messages"] >= 2 and first["tool_calls"] == 2 and first["is_sidechain"] == 1

        # Objects indexed before counts were stored: counted once at publish, then kept.
        connection.execute("UPDATE objects SET user_messages = NULL, assistant_messages = NULL, tool_calls = NULL, is_sidechain = NULL")
        index(object_ids[2], 2, 2)
        second = publish(2, sorted(object_ids))
        assert second == full_scan()
        stored = connection.execute("SELECT COUNT(*) FROM objects WHERE user_messages IS NULL").fetchone()[0]
        assert stored == 0
    finally:
        connection.close()


def test_a_batch_of_objects_commits_once_and_writes_one_fts_segment(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    connection.execute("INSERT INTO events_fts(events_fts, rank) VALUES('automerge', 0)")

    def segments() -> int:
        return int(store.fts_structure(table="events_fts")["segments"])

    def item(index: int, session_id: str, generation_id: str, epoch: str) -> dict:
        return {
            "session_id": session_id,
            "generation_id": generation_id,
            "object_id": hashlib.sha256(f"batch-{session_id}-{index}".encode()).hexdigest(),
            "desired_revision": 1,
            "provider": "claude",
            "machine_id": "cinder",
            "project": "longhouse",
            "environment": "local",
            "cwd": "/w",
            "git_repo": "r",
            "opaque_source_id": "claude/s.jsonl",
            "source_epoch": epoch,
            "records": _counting_records(1_765_000_000_000_000 + index * 100, f"b{index}"),
        }

    try:
        one_by_one = (str(uuid4()), str(uuid4()), str(uuid4()))
        before = segments()
        for index in range(3):
            store.index_object(**item(index, *one_by_one))
        assert segments() - before == 3

        batched = (str(uuid4()), str(uuid4()), str(uuid4()))
        before = segments()
        result = store.index_objects(objects=[item(index, *batched) for index in range(3)])
        assert [entry["created"] for entry in result["results"]] == [True, True, True]
        assert segments() - before == 1

        # A conflicting object rolls the whole batch back.
        conflict = item(0, *batched)
        conflict["records"] = conflict["records"][:2]
        fresh = item(9, *batched)
        events_before = connection.execute("SELECT COUNT(*) FROM events").fetchone()[0]
        with pytest.raises(ValueError):
            store.index_objects(objects=[fresh, conflict])
        assert connection.execute("SELECT COUNT(*) FROM events").fetchone()[0] == events_before
    finally:
        connection.close()


def test_the_fts_analyze_size_survives_a_restart(tmp_path):
    """A restart must not re-read both FTS indexes to re-analyze them; growth past double still does."""

    path = tmp_path / "search.db"
    connection = open_search_database(path)
    store = SearchStore(connection)
    store._maintain_after_publish()
    recorded = connection.execute("SELECT fts_analyzed_pages FROM search_meta").fetchone()[0]
    assert recorded == connection.execute("PRAGMA page_count").fetchone()[0]
    connection.close()

    statements: list[str] = []
    connection = open_search_database(path)
    connection.set_trace_callback(statements.append)
    restarted = SearchStore(connection)
    assert restarted._fts_analyzed_pages == recorded
    restarted._maintain_after_publish()
    assert not [statement for statement in statements if statement.startswith("ANALYZE")]

    restarted._fts_analyzed_pages = 1
    restarted._maintain_after_publish()
    assert [statement for statement in statements if statement.startswith("ANALYZE events_fts_data")]
    connection.close()


def test_read_connections_get_a_search_sized_page_cache(tmp_path):
    from zerg.searchd.store import READ_CACHE_KIB
    from zerg.searchd.store import open_search_read_database

    path = tmp_path / "search.db"
    open_search_database(path).close()
    connection = open_search_read_database(path)
    try:
        assert connection.execute("PRAGMA cache_size").fetchone()[0] == -READ_CACHE_KIB
    finally:
        connection.close()


def _index_and_publish_objects(store: SearchStore, *, session_id: str, generation_id: str, revision: int, objects: list[dict]) -> dict:
    """Index objects ({alias, source, records}) and publish them as one revision; return the publish result."""

    epoch = str(uuid4())
    for item in objects:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id=item["alias"],
            desired_revision=revision,
            provider="codex",
            machine_id=item.get("machine_id", "cinder"),
            project="longhouse",
            environment="local",
            cwd="/w",
            git_repo="r",
            opaque_source_id=item["source"],
            source_epoch=epoch,
            records=item["records"],
        )
    return store.publish_generation(
        session_id=session_id,
        generation_id=generation_id,
        owner_id="42",
        desired_revision=revision,
        object_count=len(objects),
        object_set_hash=object_set_hash([item["alias"] for item in objects]),
        event_count=sum(len(item["records"]) for item in objects),
        project="longhouse",
        provider="codex",
        environment="local",
        cwd="/w",
        git_repo="r",
        started_at=datetime.now(UTC).isoformat(),
    )


def _one_record(*, ordinal: int, order_time_us: int, position: int, text: str, role: str = "user") -> dict:
    return {
        "event_id": f"event-{order_time_us}-{position}-{ordinal}",
        "record_ordinal": ordinal,
        "order_time_us": order_time_us,
        "source_position": position,
        "event_subordinal": 0,
        "role": role,
        "interaction_kind": "durable_user_message" if role == "user" else None,
        "content_text": text,
        "tool_name": None,
        "tool_output_text": None,
        "tool_call_id": None,
        "thread_id": None,
        "branch_kind": None,
    }


def test_embedding_source_orders_one_microsecond_by_source_not_by_indexing_order(tmp_path):
    """Keys break a time tie by indexing order; the projector's order breaks it by machine, source and position."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id, generation_id = str(uuid4()), str(uuid4())
    t = int(datetime.now(UTC).timestamp() * 1_000_000)
    try:
        # Indexed in the opposite order from the order the projector reads them in.
        objects = [
            {"alias": "obj-b", "source": "codex/b.jsonl", "records": [_one_record(ordinal=0, order_time_us=t, position=9, text="from b")]},
            {
                "alias": "obj-a",
                "source": "codex/a.jsonl",
                "records": [
                    _one_record(ordinal=0, order_time_us=t, position=3, text="from a early"),
                    _one_record(ordinal=1, order_time_us=t, position=7, text="from a late"),
                ],
            },
            {
                "alias": "obj-c",
                "source": "codex/c.jsonl",
                "records": [_one_record(ordinal=0, order_time_us=t + 1, position=1, text="later")],
            },
        ]
        assert _index_and_publish_objects(store, session_id=session_id, generation_id=generation_id, revision=1, objects=objects)[
            "published"
        ]
        expected = ["from a early", "from a late", "from b", "later"]
        for limit in (1, 2, 10):
            after, seen = None, []
            for _ in range(10):
                page = store.read_embedding_source(
                    session_id=session_id, expected_generation_id=generation_id, expected_revision=1, after=after, limit=limit
                )
                seen.extend(record["content_text"] for record in page["records"])
                if not page["has_more"]:
                    break
                after = tuple(page["next_cursor"])
            assert seen == expected, limit
    finally:
        connection.close()


def test_a_session_with_unpublished_objects_is_not_visible_anywhere(tmp_path):
    """Objects get a session row when first indexed, but nothing serves it until publication."""

    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id, generation_id = str(uuid4()), str(uuid4())
    t = int(datetime.now(UTC).timestamp() * 1_000_000)
    try:
        store.index_object(
            session_id=session_id,
            generation_id=generation_id,
            object_id="staged-only",
            desired_revision=1,
            provider="codex",
            machine_id="cinder",
            project="longhouse",
            environment="local",
            cwd="/w",
            git_repo="r",
            opaque_source_id="codex/s.jsonl",
            source_epoch=str(uuid4()),
            records=[_one_record(ordinal=0, order_time_us=t, position=1, text="staged needle")],
        )
        assert connection.execute("SELECT COUNT(*) FROM sessions").fetchone()[0] == 1
        assert store.ping()["published_sessions"] == 0
        assert store.search_coverage(owner_id="42")["indexed_sessions"] == 0
        assert store.search(**_search_params("staged needle"))["results"] == []
        window = {"owner_id": "42", "window_start_us": t - 1, "window_end_us": t + 10, "include_test": True, "cursor": None, "limit": 10}
        assert store._worklog_sessions(**window)["items"] == []
        assert store._worklog_events(**window)["items"] == []
        assert store.read_embedding_source(
            session_id=session_id, expected_generation_id=None, expected_revision=None, after=None, limit=5
        ) == {"found": False}
        assert store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=1,
            object_count=1,
            object_set_hash=object_set_hash(["staged-only"]),
            event_count=1,
            project="longhouse",
            provider="codex",
            environment="local",
            cwd="/w",
            git_repo="r",
            started_at=datetime.now(UTC).isoformat(),
        )["published"]
        assert store.ping()["published_sessions"] == 1
        assert [row["session_id"] for row in store.search(**_search_params("staged needle"))["results"]] == [session_id]
    finally:
        connection.close()


def test_membership_revisions_decide_what_is_served_and_what_is_deleted(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    session_id, generation_id = str(uuid4()), str(uuid4())
    t = int(datetime.now(UTC).timestamp() * 1_000_000)
    try:

        def obj(alias: str, text: str, offset: int) -> dict:
            return {
                "alias": alias,
                "source": "codex/s.jsonl",
                "records": [_one_record(ordinal=0, order_time_us=t + offset, position=offset, text=text)],
            }

        keep, drop = obj("keep", "keeper needle", 0), obj("drop", "dropped needle", 1)
        assert _index_and_publish_objects(store, session_id=session_id, generation_id=generation_id, revision=1, objects=[keep, drop])[
            "published"
        ]
        sealed = {row[0]: row[1] for row in connection.execute("SELECT object_id, oid FROM objects")}
        assert len(sealed) == 2
        assert [tuple(row) for row in connection.execute("SELECT added_revision, removed_revision FROM objects ORDER BY oid")] == [
            (1, None),
            (1, None),
        ]

        # Revision 2 lists only the first object: the other's range closes there, but it keeps serving revision 1
        # until revision 2 is published.
        keep_id, drop_id = (row[0] for row in connection.execute("SELECT object_id FROM objects ORDER BY oid"))
        reuse = store.reuse_indexed_objects(
            session_id=session_id, generation_id=generation_id, desired_revision=2, object_ids=sorted([keep_id])
        )
        assert reuse == {"reused": {keep_id: 1}, "missing": [], "removed": 1}
        assert [tuple(row) for row in connection.execute("SELECT added_revision, removed_revision FROM objects ORDER BY oid")] == [
            (1, None),
            (1, 2),
        ]
        assert {row["search_event_id"] for row in store.search(**_search_params("needle"))["results"]} and len(
            store.search(**_search_params("needle"))["results"]
        ) == 1
        assert store.publish_generation(
            session_id=session_id,
            generation_id=generation_id,
            owner_id="42",
            desired_revision=2,
            object_count=1,
            object_set_hash=object_set_hash([keep_id]),
            event_count=1,
            project="longhouse",
            provider="codex",
            environment="local",
            cwd="/w",
            git_repo="r",
            started_at=datetime.now(UTC).isoformat(),
        )["published"]
        # The departed object's rows, events and postings are gone in that publication.
        assert [row[0] for row in connection.execute("SELECT object_id FROM objects")] == [keep_id]
        assert connection.execute("SELECT COUNT(*) FROM events").fetchone()[0] == 1
        assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'dropped'").fetchone()[0] == 0
        assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'keeper'").fetchone()[0] == 1
        assert drop_id not in {row[0] for row in connection.execute("SELECT object_id FROM objects")}
    finally:
        connection.close()


def test_deleting_a_session_removes_its_rows_and_postings_and_nothing_else(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    t = int(datetime.now(UTC).timestamp() * 1_000_000)
    doomed, survivor = str(uuid4()), str(uuid4())
    try:
        for session_id, text in ((doomed, "doomed needle"), (survivor, "survivor needle")):
            _publish_visibility_fixture(
                store, session_id=session_id, environment="local", hidden=False, test_scope_visible=False, order_time_us=t, text=text
            )
        survivor_events = connection.execute(
            "SELECT COUNT(*) FROM events e JOIN sessions s ON s.sid = e.sid WHERE s.session_id = ?", (survivor,)
        ).fetchone()[0]
        assert store.delete_session(session_id=doomed) == {"deleted": True, "changed": True}
        assert [row["session_id"] for row in store.search(**_search_params("needle"))["results"]] == [survivor]
        assert connection.execute("SELECT COUNT(*) FROM events").fetchone()[0] == survivor_events
        assert connection.execute("SELECT COUNT(*) FROM objects").fetchone()[0] == 1
        assert connection.execute("SELECT COUNT(*) FROM sessions").fetchone()[0] == 1
        assert connection.execute("SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'doomed'").fetchone()[0] == 0
        assert store.delete_session(session_id=doomed) == {"deleted": True, "changed": False}
    finally:
        connection.close()


def test_an_event_time_outside_the_key_space_is_rejected_whole(tmp_path):
    connection = open_search_database(tmp_path / "search.db")
    store = SearchStore(connection)
    try:
        with pytest.raises(ValueError, match="2\\*\\*52"):
            store.index_object(
                session_id=str(uuid4()),
                generation_id=str(uuid4()),
                object_id="too-late",
                desired_revision=1,
                provider="codex",
                machine_id="cinder",
                project=None,
                environment="local",
                cwd=None,
                git_repo=None,
                opaque_source_id="codex/s.jsonl",
                source_epoch=str(uuid4()),
                records=[_one_record(ordinal=0, order_time_us=1 << 52, position=0, text="x")],
            )
        assert connection.execute("SELECT COUNT(*) FROM sessions").fetchone()[0] == 0
        assert connection.execute("SELECT COUNT(*) FROM objects").fetchone()[0] == 0
    finally:
        connection.close()
