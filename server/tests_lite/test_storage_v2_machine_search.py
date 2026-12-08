from __future__ import annotations

import asyncio
import os
from types import SimpleNamespace

import pytest
from fastapi import FastAPI
from fastapi import Response
from starlette.requests import Request

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.database as zerg_database
from zerg.routers import agents_search
from zerg.routers import agents_sessions
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.session_views import MachineSearchLaneFailure
from zerg.services.session_views import MachineSessionResponse
from zerg.services.session_views import RecallMatch


def _request(path: str) -> Request:
    return Request({"type": "http", "method": "GET", "path": path, "headers": [], "query_string": b""})


def _fail_legacy_factory():
    raise AssertionError("storage-v2 machine search must not open DATABASE_URL")


def _coverage() -> dict[str, object]:
    return {
        "complete": True,
        "complete_through_commit_seq": "10",
        "unpublished_sessions": 0,
        "projector": "embeddings-test-256d-p2",
        "search_store_id": "00000000-0000-4000-8000-000000000001",
        "search_schema_generation": "searchd-test-v1",
        "catalog_lag_count": 0,
        "catalog_indexed_through": "10",
        "catalog_oldest_lag_at": None,
        "catalog_oldest_lag_seconds": None,
        "catalog_commit_seq": "10",
        "catalog_observed_at": "2026-08-02T00:00:00+00:00",
        "resident_stale": False,
        "expected_sessions": 1,
        "published_sessions": 1,
        "expected_episodes": 1,
        "current_episodes": 1,
        "invalid_vectors": 0,
        "unnormalized_vectors": 0,
        "unlocatable_episodes": 0,
        "episode_count_mismatches": 0,
        "missing_session_ids": [],
    }


def _projector_coverage(*, lag_count: int) -> agents_search._ProjectorCoveragePayload:
    return agents_search._ProjectorCoveragePayload(
        projector="search-v2",
        store_binding=None,
        lag_count=lag_count,
        indexed_through="7" if lag_count else "10",
        oldest_lag_at="2026-08-01T00:00:00+00:00" if lag_count else None,
        oldest_lag_seconds=60.0 if lag_count else None,
        commit_seq="10",
        observed_at="2026-08-02T00:00:00+00:00",
    )


def test_recall_contract_caps_search_cards_and_exposes_one_result_expansion():
    app = FastAPI()
    app.include_router(agents_search.router)
    operation = app.openapi()["paths"]["/agents/recall"]["get"]
    max_results = next(parameter for parameter in operation["parameters"] if parameter["name"] == "max_results")
    assert max_results["schema"]["maximum"] == 10
    assert all(parameter["name"] != "context_turns" for parameter in operation["parameters"])
    context_operation = app.openapi()["paths"]["/agents/recall/context"]["get"]
    assert {parameter["name"] for parameter in context_operation["parameters"]} == {
        "ref",
        "before",
        "after",
        "max_content_bytes",
    }


def test_recall_discovery_always_reserves_anchor_hydration_time():
    assert agents_search._discovery_budget(remaining_seconds=1.9) == pytest.approx(0.9)


def test_recall_release_diagnostics_are_headers_not_json(monkeypatch):
    import zerg.build_info as build_info

    monkeypatch.setattr(build_info, "load", lambda: SimpleNamespace(commit="c" * 40))
    response = Response()
    agents_search._apply_recall_diagnostic_headers(response, include_dense=True)

    assert response.headers["X-Longhouse-Commit"] == "c" * 40
    assert response.headers["X-Recall-Embedding-Dims"].isdigit()


def test_semantic_machine_search_uses_searchd_without_legacy_db(monkeypatch):
    observed = {}

    async def search_v2(**kwargs):
        observed.update(kwargs)
        return []

    monkeypatch.setattr(agents_search, "search_storage_v2_semantic_sessions", search_v2)

    response = asyncio.run(
        agents_search.semantic_search_sessions(
            query="database migration",
            project=None,
            provider=None,
            environment=None,
            include_test=False,
            days_back=14,
            limit=10,
            context_mode="forensic",
            _auth=SimpleNamespace(owner_id=7),
            _single=None,
        )
    )

    assert response.total == 0
    assert observed["owner_id"] == 7
    assert observed["query"] == "database migration"
    assert observed["environment"] is None


def test_storage_v2_machine_search_hydrates_hits_with_owner_scope(monkeypatch):
    session_id = "11111111-1111-4111-8111-111111111111"
    observed = {}

    async def search_v2(**kwargs):
        assert kwargs["owner_id"] == 7
        return [{"session_id": session_id, "content_snippet": "scoped hit"}]

    def read_sessions(requested, *, owner_id):
        observed.update(requested=requested, owner_id=owner_id)
        return [(None, None, "9")]

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_v2)
    monkeypatch.setattr(agents_search, "read_live_catalog_sessions", read_sessions)

    result = asyncio.run(
        agents_search.search_storage_v2_sessions(
            owner_id=7,
            query="scoped hit",
            project=None,
            provider=None,
            environment=None,
            days_back=14,
            limit=10,
            include_test=False,
        )
    )

    assert result == []
    assert observed == {"requested": [agents_search.UUID(session_id)], "owner_id": 7}


def test_machine_search_returns_index_hit_when_catalog_hydration_times_out(monkeypatch):
    session_id = "11111111-1111-4111-8111-111111111111"
    degraded: list[MachineSearchLaneFailure] = []

    async def search_v2(**_kwargs):
        return [
            {
                "session_id": session_id,
                "provider": "codex",
                "project": "longhouse",
                "environment": "local",
                "cwd": "/workspace/longhouse",
                "git_repo": "cipher982/longhouse",
                "started_at": "2026-08-17T00:00:00+00:00",
                "user_messages": 2,
                "assistant_messages": 3,
                "tool_calls": 4,
                "is_sidechain": 0,
                "origin_kind": "console",
                "search_event_id": 9,
                "role": "assistant",
                "content_snippet": "scoped hit",
                "rank": -2.0,
            }
        ]

    def read_sessions(_requested, *, owner_id):
        assert owner_id == 7
        raise CatalogReadError("catalog_unavailable", "catalog deadline")

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_v2)
    monkeypatch.setattr(agents_search, "read_live_catalog_sessions", read_sessions)

    result = asyncio.run(
        agents_search.search_storage_v2_sessions(
            owner_id=7,
            query="scoped hit",
            project=None,
            provider=None,
            environment=None,
            days_back=14,
            limit=10,
            include_test=False,
            degraded=degraded,
        )
    )

    assert isinstance(result[0], MachineSessionResponse)
    assert result[0].id == session_id
    assert result[0].match_snippet == "scoped hit"
    assert degraded[0].lane == "catalog"


def test_machine_search_batches_catalog_hydration(monkeypatch):
    rows = [
        {
            "session_id": f"00000000-0000-4000-8000-{index:012d}",
            "environment": "production",
            "user_messages": 1,
        }
        for index in range(100)
    ]
    page_sizes: list[int] = []

    async def search_v2(**_kwargs):
        return rows

    def read_sessions(requested, *, owner_id):
        assert owner_id == 7
        page_sizes.append(len(requested))
        return [(None, None, "9") for _ in requested]

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_v2)
    monkeypatch.setattr(agents_search, "read_live_catalog_sessions", read_sessions)

    result = asyncio.run(
        agents_search.search_storage_v2_sessions(
            owner_id=7,
            query="scoped hit",
            project=None,
            provider=None,
            environment=None,
            days_back=14,
            limit=21,
            include_test=False,
        )
    )

    assert result == []
    assert page_sizes == [20, 20]


def test_recall_machine_search_uses_searchd_without_legacy_db(monkeypatch):
    observed = {}

    async def search_v2(**kwargs):
        observed.update(kwargs)
        return [
            {
                "session_id": "11111111-1111-4111-8111-111111111111",
                "generation_id": "22222222-2222-4222-8222-222222222222",
                "search_event_id": 9,
                "record_ordinal": 4,
                "content_snippet": "the migration completed",
                "environment": "production",
                "rank": -2.0,
            }
        ]

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_v2)

    async def projector_coverage(**_kwargs):
        return _projector_coverage(lag_count=2)

    monkeypatch.setattr(agents_search, "_read_projection_coverage", projector_coverage)

    async def context_v2(**kwargs):
        assert kwargs["search_event_id"] == 9
        return {
            "evidence_status": "complete",
            "evidence_reason": None,
            "anchor_event_id": 9,
            "total_events": 12,
            "context": [
                {
                    "search_event_id": 9,
                    "event_id": "event-9",
                    "source_object_id": "a" * 64,
                    "record_ordinal": 4,
                    "order_time_us": 100,
                    "role": "user",
                    "content_text": "please migrate",
                    "tool_name": None,
                }
            ],
            "timing": {"admit_ms": 0.0, "sql_ms": 0.1, "active_readers": 1, "queued_readers": 0},
        }

    monkeypatch.setattr(agents_search, "search_storage_v2_context", context_v2)
    response = asyncio.run(
        agents_search.recall_sessions(
            request=_request("/api/agents/recall"),
            query="migration",
            project=None,
            provider=None,
            include_test=False,
            since_days=90,
            max_results=5,
            include_automation=False,
            mode="lexical",
            _auth=SimpleNamespace(owner_id=7),
            _single=None,
        )
    )

    assert response.total == 1
    assert response.results[0].snippet == "the migration completed"
    assert response.results[0].matched_by == ["lexical"]
    assert response.results[0].ref.startswith("rr1_")
    assert response.coverage is not None
    assert response.coverage.complete is False
    assert response.coverage.lagging_sessions == 2
    assert observed["include_snippets"] is False


def test_recall_reports_a_cut_short_keyword_walk_as_partial_not_degraded(monkeypatch):
    """The lane served results, so it is partial; reporting it as degraded broke the response contract (a 500)."""

    async def search_v2(**kwargs):
        kwargs["degraded"].append(
            agents_search.MachineSearchLaneFailure(
                lane="lexical",
                status_code=503,
                code=agents_search.SEARCH_CUT_SHORT_CODE,
                message=agents_search.SEARCH_CUT_SHORT_MESSAGE,
                reason="stopped after 256 matches, newest first",
            )
        )
        return [
            {
                "session_id": "11111111-1111-4111-8111-111111111111",
                "generation_id": "22222222-2222-4222-8222-222222222222",
                "search_event_id": 9,
                "record_ordinal": 4,
                "content_snippet": "the migration completed",
                "environment": "production",
                "rank": -2.0,
            }
        ]

    async def projector_coverage(**_kwargs):
        return _projector_coverage(lag_count=0)

    async def context_v2(**_kwargs):
        return {
            "evidence_status": "complete",
            "evidence_reason": None,
            "anchor_event_id": 9,
            "total_events": 12,
            "context": [
                {
                    "search_event_id": 9,
                    "event_id": "event-9",
                    "source_object_id": "a" * 64,
                    "record_ordinal": 4,
                    "order_time_us": 100,
                    "role": "user",
                    "content_text": "please migrate",
                    "tool_name": None,
                }
            ],
            "timing": {"admit_ms": 0.0, "sql_ms": 0.1, "active_readers": 1, "queued_readers": 0},
        }

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_v2)
    monkeypatch.setattr(agents_search, "_read_projection_coverage", projector_coverage)
    monkeypatch.setattr(agents_search, "search_storage_v2_context", context_v2)
    response = asyncio.run(
        agents_search.recall_sessions(
            request=_request("/api/agents/recall"),
            query="migration",
            project=None,
            provider=None,
            include_test=False,
            since_days=90,
            max_results=5,
            include_automation=False,
            mode="lexical",
            _auth=SimpleNamespace(owner_id=7),
            _single=None,
        )
    )

    assert response.lanes == ["lexical"]
    assert response.degraded == []
    assert [(note.lane, note.code) for note in response.partial] == [("lexical", "search_cut_short")]
    assert response.total == 1


def test_recall_rejects_unknown_query_parameters_before_search():
    request = Request(
        {
            "type": "http",
            "method": "GET",
            "path": "/api/agents/recall",
            "headers": [],
            "query_string": b"query=migration&limti=10",
        }
    )

    with pytest.raises(agents_search.HTTPException) as exc_info:
        asyncio.run(
            agents_search.recall_sessions(
                request=request,
                query="migration",
                project=None,
                provider=None,
                include_test=False,
                since_days=90,
                max_results=5,
                include_automation=False,
                mode="lexical",
                _auth=SimpleNamespace(owner_id=7),
                _single=None,
            )
        )

    assert exc_info.value.status_code == 422
    assert exc_info.value.detail["parameters"] == ["limti"]


def test_recall_rejects_legacy_bulk_context_parameters_before_search():
    request = Request(
        {
            "type": "http",
            "method": "GET",
            "path": "/api/agents/recall",
            "headers": [],
            "query_string": b"query=migration&context_turns=3",
        }
    )

    with pytest.raises(agents_search.HTTPException) as exc_info:
        asyncio.run(
            agents_search.recall_sessions(
                request=request,
                query="migration",
                project=None,
                provider=None,
                include_test=False,
                since_days=90,
                max_results=5,
                include_automation=False,
                mode="lexical",
                _auth=SimpleNamespace(owner_id=7),
                _single=None,
            )
        )

    assert exc_info.value.status_code == 422
    assert exc_info.value.detail["code"] == "unknown_query_parameters"
    assert exc_info.value.detail["parameters"] == ["context_turns"]


def test_semantic_session_search_overfetches_and_filters_hidden_autonomous_hits(monkeypatch):
    observed = {}
    session_ids = [f"00000000-0000-4000-8000-{index:012d}" for index in range(1, 6)]

    async def dense_matches(**kwargs):
        observed.update(kwargs)
        return [RecallMatch(session_id=session_id, chunk_index=0, score=1.0 - index / 10) for index, session_id in enumerate(session_ids)]

    class FakeSession:
        def __init__(self, session_id, *, hidden=False, user_messages=1, sidechain=False):
            self.id = session_id
            self.user_hidden_from_timeline = hidden
            self.user_messages = user_messages
            self.is_sidechain = sidechain
            self.environment = "production"

        def model_copy(self, *, update):
            self.match_score = update["match_score"]
            return self

    sessions = {
        session_ids[0]: FakeSession(session_ids[0], hidden=True),
        session_ids[1]: FakeSession(session_ids[1], user_messages=0),
        session_ids[2]: FakeSession(session_ids[2], sidechain=True),
        session_ids[3]: FakeSession(session_ids[3]),
        session_ids[4]: FakeSession(session_ids[4]),
    }

    def read_session(session_id, *, owner_id):
        assert owner_id == 7
        return sessions[str(session_id)], None, "10"

    monkeypatch.setattr(agents_search, "_semantic_recall_matches", dense_matches)
    monkeypatch.setattr(agents_search, "read_live_catalog_session", read_session)

    result = asyncio.run(
        agents_search.search_storage_v2_semantic_sessions(
            owner_id=7,
            query="migration",
            project=None,
            provider=None,
            environment=None,
            days_back=14,
            limit=2,
            include_test=False,
        )
    )

    assert observed["max_results"] == 10
    assert [session.id for session in result] == session_ids[-2:]


def test_machine_session_list_query_uses_searchd_without_legacy_db(monkeypatch):
    observed = {}

    async def search_v2(**kwargs):
        observed.update(kwargs)
        return []

    monkeypatch.setattr(zerg_database, "get_session_factory", _fail_legacy_factory)
    monkeypatch.setattr(agents_sessions, "search_storage_v2_sessions", search_v2)

    response = asyncio.run(
        agents_sessions.list_sessions(
            project=None,
            provider=None,
            environment=None,
            include_test=False,
            hide_autonomous=True,
            include_automation=False,
            device_id=None,
            days_back=14,
            query="storage v2",
            limit=20,
            offset=0,
            sort=None,
            mode="lexical",
            context_mode="forensic",
            db=None,
            _auth=SimpleNamespace(owner_id=9),
            _single=None,
        )
    )

    assert response.total == 0
    assert observed["owner_id"] == 9


def test_machine_search_reports_partial_lexical_coverage_on_hits_and_misses(monkeypatch):
    async def search_v2(**_kwargs):
        return []

    async def coverage(**_kwargs):
        return {
            "indexed_sessions": 3,
            "expected_sessions": 5,
            "complete": False,
            "lagging_sessions": 2,
            "providers": ["codex"],
            "oldest_session_at": "2026-08-01T00:00:00+00:00",
            "newest_session_at": "2026-08-02T00:00:00+00:00",
        }

    monkeypatch.setattr(agents_sessions, "search_storage_v2_sessions", search_v2)
    monkeypatch.setattr(agents_sessions, "read_search_coverage", coverage)

    # Route coverage comes from the combined lexical scope/projector helper.
    response = asyncio.run(
        agents_sessions.list_sessions(
            project=None,
            provider=None,
            environment=None,
            include_test=False,
            hide_autonomous=True,
            include_automation=False,
            device_id=None,
            days_back=14,
            query="missing",
            limit=20,
            offset=0,
            sort=None,
            mode="lexical",
            context_mode="forensic",
            db=None,
            _auth=SimpleNamespace(owner_id=9),
            _single=None,
        )
    )
    assert response.coverage is not None
    assert response.coverage.complete is False
    assert response.coverage.indexed_sessions == 3
    assert response.coverage.expected_sessions == 5


def test_lexical_coverage_combines_index_scope_with_projector_lag(monkeypatch):
    class Client:
        async def call(self, method, _params, **_kwargs):
            if method == "search.coverage.v2":
                return {"indexed_sessions": 3, "providers": ["codex"], "oldest_session_at": None, "newest_session_at": None}
            return _projector_coverage(lag_count=2).model_dump()

    monkeypatch.setattr(agents_search, "get_searchd_client", lambda: Client())
    import zerg.services.catalogd_supervisor as catalogd_supervisor

    monkeypatch.setattr(catalogd_supervisor, "get_catalogd_client", lambda: Client())

    coverage = asyncio.run(agents_search.read_search_coverage(owner_id=7))

    assert coverage is not None
    assert coverage["indexed_sessions"] == 3
    assert coverage["expected_sessions"] == 5
    assert coverage["complete"] is False


def test_empty_lexical_recall_reports_projector_lag(monkeypatch):
    async def search_v2(**_kwargs):
        return []

    async def projector_coverage(**_kwargs):
        return _projector_coverage(lag_count=2)

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_v2)
    monkeypatch.setattr(agents_search, "_read_projection_coverage", projector_coverage)
    response = asyncio.run(
        agents_search.recall_sessions(
            request=_request("/api/agents/recall"),
            query="missing",
            project=None,
            provider=None,
            include_test=False,
            since_days=90,
            max_results=5,
            include_automation=False,
            mode="lexical",
            _auth=SimpleNamespace(owner_id=7),
            _single=None,
        )
    )
    assert response.total == 0
    assert response.coverage is not None
    assert response.coverage.complete is False
    assert response.coverage.lagging_sessions == 2


def test_machine_search_hit_carries_the_matched_event_role(monkeypatch):
    session_id = "22222222-2222-4222-8222-222222222222"

    class _Session:
        user_hidden_from_timeline = False
        environment = "test"
        user_messages = 1
        device_id = "device"

        def model_copy(self, *, update):
            return update

    async def search_v2(**_kwargs):
        return [{"session_id": session_id, "content_snippet": "joined marker", "role": "assistant", "rank": 0.0}]

    def read_sessions(requested, *, owner_id):
        return [(_Session(), None, "9") for _ in requested]

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_v2)
    monkeypatch.setattr(agents_search, "read_live_catalog_sessions", read_sessions)

    result = asyncio.run(
        agents_search.search_storage_v2_sessions(
            owner_id=7,
            query="joined marker",
            project=None,
            provider=None,
            environment=None,
            days_back=1,
            limit=10,
            include_test=True,
        )
    )

    assert result == [{"match_snippet": "joined marker", "match_role": "assistant", "match_score": 0.0}]
