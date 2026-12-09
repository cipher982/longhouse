from __future__ import annotations

import asyncio
import json
import os
from copy import deepcopy
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace
from uuid import uuid4

import pytest
from fastapi import HTTPException

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.routers.agents_search as agents_search
import zerg.routers.timeline as timeline_router
import zerg.services.live_catalog_timeline as live_catalog_timeline
import zerg.services.runtime_admission as runtime_admission_module
from zerg.catalogd.models import StorageSession
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.state_writer import read_typed_session_heads
from zerg.catalogd.store import CatalogStore
from zerg.database import make_live_engine
from zerg.database import make_sessionmaker
from zerg.machine_evidence import canonical_evidence_hash
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveInteractionRequest
from zerg.models.live_store import LiveLaunchReadiness
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSession as LiveSessionRow
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveTimelineCard
from zerg.models.live_store import LiveUser
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.live_catalog_timeline import _timeline_card_signature
from zerg.services.live_catalog_timeline import list_live_catalog_timeline
from zerg.services.live_catalog_timeline import project_catalog_session_facts
from zerg.services.live_catalog_timeline import project_catalog_sessions_snapshot
from zerg.services.live_catalog_timeline import project_catalog_timeline_snapshot
from zerg.services.live_catalog_timeline import read_live_catalog_session
from zerg.services.session_runtime import RuntimeEventIngest
from zerg.services.session_views import RecallMatch
from zerg.services.session_views import SessionResponse
from zerg.services.timeline_session_listing import TimelineSessionListParams


def _params(**overrides):
    values = {
        "project": None,
        "provider": None,
        "environment": None,
        "include_test": False,
        "hide_autonomous": True,
        "include_automation": False,
        "device_id": None,
        "days_back": 14,
        "query": None,
        "limit": 20,
        "offset": 0,
        "sort": None,
        "mode": "lexical",
        "context_mode": "forensic",
    }
    values.update(overrides)
    return TimelineSessionListParams(**values)


def test_timeline_card_signature_ignores_global_commit_coordinates():
    payload = {
        "head": {
            "runtime_version": 41,
            "session_state": {
                "commit_seq": 41,
                "activity": {"state": "idle"},
            },
        },
    }

    def card(value):
        return SimpleNamespace(model_dump=lambda mode: deepcopy(value))

    baseline = _timeline_card_signature(card(payload))
    advanced = deepcopy(payload)
    advanced["head"]["runtime_version"] = 42
    advanced["head"]["session_state"]["commit_seq"] = 42
    assert _timeline_card_signature(card(advanced)) == baseline

    changed = deepcopy(advanced)
    changed["head"]["session_state"]["activity"]["state"] = "thinking"
    assert _timeline_card_signature(card(changed)) != baseline


def test_live_catalog_timeline_does_not_rescan_on_pubsub_timeout(monkeypatch):
    class Request:
        def __init__(self):
            self.disconnect_checks = 0

        async def is_disconnected(self):
            self.disconnect_checks += 1
            return self.disconnect_checks > 1

    class Subscription:
        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return None

        def take_overflow(self):
            return False

        async def next_message(self, *, timeout):
            assert timeout == 5.0
            return None

    class Bus:
        stream_epoch = "epoch-1"

        def peek_latest_seq(self, _topic):
            return 0

        def subscribe(self, _topic, *, since_seq):
            assert since_seq == 0
            return Subscription()

    calls = 0

    def list_snapshot(**_kwargs):
        nonlocal calls
        calls += 1
        return SimpleNamespace(sessions=[], total=0, has_real_sessions=False)

    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: Bus())
    runtime = SimpleNamespace(
        runtime_epoch="runtime-test",
        admission="open",
        host_lifecycle=lambda: {
            "type": "host.lifecycle",
            "state": "serving",
            "runtime_epoch": "runtime-test",
            "attempt_id": None,
            "phase": None,
            "expected_back_by": None,
            "deadline": None,
            "cutoff": None,
        },
    )
    monkeypatch.setattr(runtime_admission_module, "runtime_admission", lambda: runtime)
    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_timeline(
            Request(),
            params=_params(),
            skip_initial_replay=True,
            owner_id=1,
        )
        return [event async for event in stream]

    events = asyncio.run(collect())

    assert events[0]["event"] == "connected"
    connected = json.loads(events[0]["data"])
    assert connected["runtime_epoch"] == "runtime-test"
    assert connected["admission"] == "open"
    assert events[1]["event"] == "host_lifecycle"
    assert json.loads(events[1]["data"]) == runtime.host_lifecycle()
    assert calls == 1


def test_live_catalog_timeline_coalesces_queued_pubsub_wakes(monkeypatch):
    class Request:
        def __init__(self):
            self.disconnect_checks = 0

        async def is_disconnected(self):
            self.disconnect_checks += 1
            return self.disconnect_checks > 1

    class Subscription:
        def __init__(self):
            self.drained = 0

        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return None

        def take_overflow(self):
            return False

        async def next_message(self, *, timeout):
            assert timeout == 5.0
            return SimpleNamespace(payload={"wake": "first"})

        def drain_nowait(self):
            self.drained += 2
            return 2

    subscription = Subscription()

    class Bus:
        stream_epoch = "epoch-1"

        def peek_latest_seq(self, _topic):
            return 0

        def subscribe(self, _topic, *, since_seq):
            assert since_seq == 0
            return subscription

    calls = 0

    def list_snapshot(**_kwargs):
        nonlocal calls
        calls += 1
        return SimpleNamespace(sessions=[], total=0, has_real_sessions=False)

    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: Bus())
    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_timeline(
            Request(),
            params=_params(),
            skip_initial_replay=True,
            owner_id=1,
        )
        return [event async for event in stream]

    events = asyncio.run(collect())

    assert events[0]["event"] == "connected"
    connected = json.loads(events[0]["data"])
    assert connected["message"] == "Timeline session stream connected"
    assert connected["runtime_epoch"]
    assert connected["admission"] in {"open", "pending", "draining"}
    assert events[1]["event"] == "host_lifecycle"
    assert calls == 2
    assert subscription.drained == 2


def test_live_catalog_timeline_preserves_queued_lifecycle_when_coalescing(monkeypatch):
    class Request:
        async def is_disconnected(self):
            return False

    initial = {
        "type": "host.lifecycle",
        "state": "serving",
        "runtime_epoch": "runtime-test",
        "attempt_id": None,
        "phase": None,
        "expected_back_by": None,
        "deadline": None,
        "cutoff": None,
    }
    final = {**initial, "state": "updating", "attempt_id": "attempt-1", "phase": "drain"}
    runtime = SimpleNamespace(runtime_epoch="runtime-test", admission="open", host_lifecycle=lambda: initial)
    monkeypatch.setattr(runtime_admission_module, "runtime_admission", lambda: runtime)

    class Subscription:
        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return None

        def take_overflow(self):
            return False

        async def next_message(self, *, timeout):
            assert timeout == 5.0
            return SimpleNamespace(payload={"wake": "first"})

        def drain_nowait_messages(self):
            return [
                SimpleNamespace(payload={"wake": "coalesced"}),
                SimpleNamespace(payload={"kind": "runtime_lifecycle", "host_lifecycle": final, "drain_complete": True}),
            ]

    subscription = Subscription()

    class Bus:
        stream_epoch = "epoch-1"

        def peek_latest_seq(self, _topic):
            return 0

        def subscribe(self, topic, *, since_seq):
            assert topic == "timeline"
            assert since_seq == 0
            return subscription

    calls = 0

    def list_snapshot(**_kwargs):
        nonlocal calls
        calls += 1
        return SimpleNamespace(sessions=[], total=0, has_real_sessions=False)

    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: Bus())
    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_timeline(
            Request(),
            params=_params(),
            skip_initial_replay=True,
            owner_id=1,
        )
        return [event async for event in stream]

    events = asyncio.run(collect())

    assert [event["event"] for event in events] == ["connected", "host_lifecycle", "host_lifecycle"]
    assert json.loads(events[-1]["data"]) == final
    assert calls == 1


def test_live_catalog_timeline_survives_catalog_pressure_after_headers(monkeypatch):
    class Request:
        def __init__(self):
            self.disconnect_checks = 0

        async def is_disconnected(self):
            self.disconnect_checks += 1
            return self.disconnect_checks > 2

    class Subscription:
        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return None

        def take_overflow(self):
            return False

        async def next_message(self, *, timeout):
            assert timeout == 5.0
            return SimpleNamespace(payload={"session_id": "6f0c3a52-1d7e-4c8e-9a51-0b8f2f3c9d10"})

        def drain_nowait(self):
            return 0

    class Bus:
        stream_epoch = "epoch-1"

        def peek_latest_seq(self, _topic):
            return 0

        def subscribe(self, _topic, *, since_seq):
            assert since_seq == 0
            return Subscription()

    calls = 0
    sleeps = []

    def list_snapshot(**_kwargs):
        nonlocal calls
        calls += 1
        if calls in {1, 3}:
            raise CatalogReadError("resource_exhausted", "catalog read lane is full")
        return SimpleNamespace(sessions=[], total=0, has_real_sessions=False)

    async def fake_sleep(seconds):
        sleeps.append(seconds)

    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: Bus())
    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)
    monkeypatch.setattr(live_catalog_timeline.asyncio, "sleep", fake_sleep)

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_timeline(
            Request(),
            params=_params(),
            skip_initial_replay=True,
            owner_id=1,
        )
        return [event async for event in stream]

    events = asyncio.run(collect())

    assert events[0]["event"] == "connected"
    connected = json.loads(events[0]["data"])
    assert connected["message"] == "Timeline session stream connected"
    assert connected["runtime_epoch"]
    assert connected["admission"] in {"open", "pending", "draining"}
    assert events[1]["event"] == "host_lifecycle"
    assert calls == 3
    assert sleeps == [1.0]


def _snapshot(db, params: TimelineSessionListParams):
    return CatalogStore(db.get_bind()).list_session_timeline(
        project=params.project,
        provider=params.provider,
        environment=params.environment,
        include_test=params.include_test,
        hide_autonomous=params.hide_autonomous,
        include_automation=params.include_automation,
        device_id=params.device_id,
        days_back=params.days_back,
        limit=params.limit,
        offset=params.offset,
    )


def test_detail_read_has_no_legacy_serve_kill_switch(monkeypatch):
    session_id = str(uuid4())
    projected = object()
    canonical_snapshot = {
        "found": True,
        "commit_seq": "7",
        "observed_at": datetime.now(timezone.utc).isoformat(),
        "legacy_facts": {"session": {"session_id": session_id}},
        "heads": [],
        "heads_truncated": False,
    }
    monkeypatch.setenv("LONGHOUSE_SESSION_STATE_DETAIL_SERVE", "legacy")
    monkeypatch.setattr(
        live_catalog_timeline,
        "shadow_session_state_snapshot",
        lambda *_args, **_kwargs: canonical_snapshot,
    )

    def project(facts, *, observed_at, canonical_heads=None, commit_seq=None):
        assert facts is canonical_snapshot["legacy_facts"]
        assert observed_at.tzinfo is not None
        assert canonical_heads == []
        assert commit_seq == 7
        return projected

    monkeypatch.setattr(live_catalog_timeline, "project_catalog_session_facts", project)

    result, provider_alias, commit_seq = read_live_catalog_session(session_id, owner_id=3)

    assert result is projected
    assert provider_alias is None
    assert commit_seq == "7"


def test_canonical_host_projection_preserves_same_snapshot_liveness():
    observed_at = datetime.now(timezone.utc)
    host = live_catalog_timeline._host_facts(
        {"machine_heartbeat": {"received_at": observed_at.isoformat(), "is_offline": False}},
        now=observed_at,
    )

    assert host.state == "online"
    assert host.observed_at == observed_at


def test_canonical_detail_projects_one_owner_scoped_snapshot(monkeypatch):
    session_id = str(uuid4())

    class _Projected:
        """Stand-in for SessionResponse: the read stamps provider_session_id via model_copy."""

        provider_session_id: str | None = None

        def model_copy(self, *, update):
            clone = _Projected()
            clone.__dict__.update(self.__dict__)
            clone.__dict__.update(update)
            return clone

    projected = _Projected()
    heads = [{"family": "activity"}]
    canonical_snapshot = {
        "found": True,
        "commit_seq": "19",
        "observed_at": datetime.now(timezone.utc).isoformat(),
        "legacy_facts": {"session": {"session_id": session_id}, "provider_alias": "thread-1"},
        "heads": heads,
        "heads_truncated": False,
    }

    def shadow(requested, *, owner_id):
        assert requested == session_id
        assert owner_id == 3
        return canonical_snapshot

    def project(facts, *, observed_at, canonical_heads=None, commit_seq=None):
        assert facts is canonical_snapshot["legacy_facts"]
        assert canonical_heads is heads
        assert commit_seq == 19
        return projected

    monkeypatch.setattr(live_catalog_timeline, "shadow_session_state_snapshot", shadow)
    monkeypatch.setattr(live_catalog_timeline, "project_catalog_session_facts", project)

    result, provider_alias, commit_seq = read_live_catalog_session(session_id, owner_id=3)

    assert result.provider_session_id == "thread-1", "the body must carry the provider-native id"
    assert provider_alias == "thread-1"
    assert commit_seq == "19"


@pytest.mark.parametrize(
    ("snapshot_update", "expected_code"),
    [
        ({"heads": None}, "invalid_catalog_snapshot"),
        ({"legacy_facts": None}, "invalid_catalog_snapshot"),
    ],
)
def test_canonical_detail_fails_closed_on_incomplete_snapshot(monkeypatch, snapshot_update, expected_code):
    session_id = str(uuid4())
    snapshot = {
        "found": True,
        "commit_seq": "23",
        "observed_at": datetime.now(timezone.utc).isoformat(),
        "legacy_facts": {"session": {"session_id": session_id}},
        "heads": [],
        "heads_truncated": False,
        **snapshot_update,
    }
    monkeypatch.setattr(live_catalog_timeline, "shadow_session_state_snapshot", lambda *_args, **_kwargs: snapshot)
    with pytest.raises(CatalogReadError) as raised:
        read_live_catalog_session(session_id, owner_id=3)

    assert raised.value.code == expected_code


def test_canonical_detail_requires_owner_scope_before_catalog_read(monkeypatch):
    monkeypatch.setattr(
        live_catalog_timeline,
        "shadow_session_state_snapshot",
        lambda *_args, **_kwargs: pytest.fail("unscoped canonical detail must not read catalog state"),
    )

    with pytest.raises(CatalogReadError) as raised:
        read_live_catalog_session(uuid4(), owner_id=None)

    assert raised.value.code == "canonical_owner_required"


@pytest.mark.asyncio
async def test_storage_v2_browser_search_reports_lexical_rebuild_coverage(monkeypatch):
    async def search_matches(**_kwargs):
        return [], ["lexical"]

    async def coverage(**_kwargs):
        return {
            "indexed_sessions": 3,
            "expected_sessions": 5,
            "complete": False,
            "lagging_sessions": 2,
        }

    monkeypatch.setattr(timeline_router._search_router, "search_session_matches", search_matches)
    monkeypatch.setattr(timeline_router._search_router, "read_search_coverage", coverage)

    result = await timeline_router._search_storage_v2_timeline(owner_id=7, params=_params(query="needle"))

    assert result.total == 0
    assert result.coverage is not None
    assert result.coverage.model_dump(include={"indexed_sessions", "expected_sessions", "complete", "lagging_sessions"}) == {
        "indexed_sessions": 3,
        "expected_sessions": 5,
        "complete": False,
        "lagging_sessions": 2,
    }


@pytest.mark.asyncio
async def test_storage_v2_browser_search_batches_catalog_hydration(monkeypatch):
    session_ids = [uuid4() for _ in range(12)]
    active = 0
    maximum_active = 0
    page_sizes: list[int] = []

    async def search_rows(*, limit, **_kwargs):
        # One bounded index walk, whatever the page size.
        assert limit <= 200
        return [
            {
                "session_id": str(session_id),
                "content_snippet": "bounded hit",
                "rank": float(index + 1),
            }
            for index, session_id in enumerate(session_ids)
        ]

    async def fake_to_thread(function, *args, **kwargs):
        nonlocal active, maximum_active
        active += 1
        maximum_active = max(maximum_active, active)
        await asyncio.sleep(0)
        try:
            return function(*args, **kwargs)
        finally:
            active -= 1

    def read_sessions(requested, *, owner_id):
        page_sizes.append(len(requested))
        return [
            (
                SessionResponse.model_construct(
                    id=str(session_id),
                    user_hidden_from_timeline=False,
                    environment="development",
                    user_messages=1,
                    timeline_anchor_at=datetime.now(timezone.utc),
                    origin_label="cube",
                    match_snippet=None,
                    match_score=None,
                ),
                None,
                "9",
            )
            for session_id in requested
        ]

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_rows)
    monkeypatch.setattr(timeline_router, "read_live_catalog_sessions", read_sessions)
    monkeypatch.setattr(timeline_router.asyncio, "to_thread", fake_to_thread)

    result = await timeline_router._search_storage_v2_timeline(owner_id=7, params=_params(query="needle", limit=12))

    assert result.total == 12
    assert maximum_active == 1
    assert page_sizes == [12]


@pytest.mark.asyncio
async def test_storage_v2_browser_search_semantic_mode_runs_only_the_dense_lane(monkeypatch):
    session_id = uuid4()
    calls: list[str] = []

    async def search_rows(**_kwargs):
        calls.append("lexical")
        return []

    async def semantic_matches(**kwargs):
        calls.append("dense")
        return [RecallMatch(session_id=str(session_id), chunk_index=0, score=0.9, evidence="a paraphrase")]

    def read_sessions(requested, *, owner_id):
        return [
            (
                SessionResponse.model_construct(
                    id=str(session_id),
                    user_hidden_from_timeline=False,
                    environment="development",
                    user_messages=1,
                    timeline_anchor_at=datetime.now(timezone.utc),
                    origin_label="cube",
                    match_snippet=None,
                    match_score=None,
                ),
                None,
                "9",
            )
            for _session_id in requested
        ]

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_rows)
    monkeypatch.setattr(agents_search, "_semantic_recall_matches", semantic_matches)
    monkeypatch.setattr(timeline_router, "read_live_catalog_sessions", read_sessions)

    result = await timeline_router._search_storage_v2_timeline(
        owner_id=7,
        params=_params(query="needle", mode="semantic"),
    )

    # A request that named one lane must not run the other, or "finds by
    # meaning" is just keyword search wearing a different label.
    assert calls == ["dense"]
    assert result.lanes == ["dense"]
    assert result.sessions[0].head.match_snippet == "a paraphrase"


@pytest.mark.asyncio
async def test_storage_v2_browser_search_hybrid_fuses_both_lanes(monkeypatch):
    lexical_only = uuid4()
    shared = uuid4()
    dense_only = uuid4()

    async def search_rows(**_kwargs):
        return [
            {"session_id": str(lexical_only), "content_snippet": "lex", "rank": 1.0},
            {"session_id": str(shared), "content_snippet": "lex", "rank": 2.0},
        ]

    async def semantic_matches(**_kwargs):
        return [
            RecallMatch(session_id=str(shared), chunk_index=0, score=0.9, evidence="dense"),
            RecallMatch(session_id=str(dense_only), chunk_index=0, score=0.8, evidence="dense"),
        ]

    def read_sessions(requested, *, owner_id):
        return [
            (
                SessionResponse.model_construct(
                    id=str(session_id),
                    user_hidden_from_timeline=False,
                    environment="development",
                    user_messages=1,
                    timeline_anchor_at=datetime.now(timezone.utc),
                    origin_label="cube",
                    match_snippet=None,
                    match_score=None,
                ),
                None,
                "9",
            )
            for session_id in requested
        ]

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_rows)
    monkeypatch.setattr(agents_search, "_semantic_recall_matches", semantic_matches)
    monkeypatch.setattr(timeline_router, "read_live_catalog_sessions", read_sessions)

    result = await timeline_router._search_storage_v2_timeline(
        owner_id=7,
        params=_params(query="needle", mode="hybrid"),
    )

    assert result.lanes == ["lexical", "dense"]
    assert result.degraded == []
    # Agreement outranks either lane's solo hits, and every ranked id survives.
    assert [card.head.id for card in result.sessions] == [str(shared), str(lexical_only), str(dense_only)]


@pytest.mark.asyncio
async def test_storage_v2_browser_search_hybrid_reports_a_dead_lane(monkeypatch):
    session_id = uuid4()

    async def search_rows(**_kwargs):
        return [{"session_id": str(session_id), "content_snippet": "lex", "rank": 1.0}]

    async def semantic_matches(**_kwargs):
        raise HTTPException(
            status_code=503,
            detail={"code": "search_unavailable", "message": "The derived search index is unavailable."},
        )

    def read_sessions(requested, *, owner_id):
        return [
            (
                SessionResponse.model_construct(
                    id=str(session_id),
                    user_hidden_from_timeline=False,
                    environment="development",
                    user_messages=1,
                    timeline_anchor_at=datetime.now(timezone.utc),
                    origin_label="cube",
                    match_snippet=None,
                    match_score=None,
                ),
                None,
                "9",
            )
            for _session_id in requested
        ]

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_rows)
    monkeypatch.setattr(agents_search, "_semantic_recall_matches", semantic_matches)
    monkeypatch.setattr(timeline_router, "read_live_catalog_sessions", read_sessions)

    result = await timeline_router._search_storage_v2_timeline(
        owner_id=7,
        params=_params(query="needle", mode="hybrid"),
    )

    # A half-served hybrid is a result the caller can judge; the same request
    # must never come back looking like a complete two-lane answer.
    assert result.lanes == ["lexical"]
    assert [failure.lane for failure in result.degraded] == ["dense"]
    assert result.degraded[0].code == "search_unavailable"
    assert result.total == 1


@pytest.mark.asyncio
async def test_storage_v2_browser_search_rejects_an_unknown_mode(monkeypatch):
    async def search_rows(**_kwargs):
        pytest.fail("an unknown mode must not reach the index")

    monkeypatch.setattr(agents_search, "search_storage_v2_rows", search_rows)

    with pytest.raises(HTTPException) as raised:
        await timeline_router._search_storage_v2_timeline(
            owner_id=7,
            params=_params(query="needle", mode="fuzzy"),
        )

    assert raised.value.status_code == 422
    assert raised.value.detail["code"] == "search_mode_unknown"


def test_canonical_timeline_projects_all_rows_at_snapshot_commit(monkeypatch):
    projected = SimpleNamespace(
        id=str(uuid4()),
        timeline_anchor_at=datetime.now(timezone.utc),
        origin_label="prod",
        environment="prod",
    )
    heads = [{"family": "activity"}]
    snapshot = {
        "commit_seq": "31",
        "observed_at": datetime.now(timezone.utc).isoformat(),
        "rows": [{"thread_id": projected.id, "facts": {"catalog": {}}, "heads": heads, "heads_truncated": False}],
        "total": 1,
        "has_real_sessions": True,
    }
    captured = {}

    def canonical(params, *, owner_id, single_attempt=False):
        captured.update(params=params, owner_id=owner_id)
        return snapshot

    def project(facts, *, observed_at, canonical_heads=None, commit_seq=None):
        assert facts is snapshot["rows"][0]["facts"]
        assert canonical_heads is heads
        assert commit_seq == 31
        return projected

    monkeypatch.setattr(live_catalog_timeline, "canonical_timeline_snapshot", canonical)
    monkeypatch.setattr(live_catalog_timeline, "project_catalog_session_facts", project)
    monkeypatch.setattr(
        live_catalog_timeline,
        "TimelineSessionCardResponse",
        lambda **kwargs: SimpleNamespace(**kwargs),
    )
    monkeypatch.setattr(
        live_catalog_timeline,
        "TimelineSessionsListResponse",
        lambda **kwargs: SimpleNamespace(**kwargs),
    )

    result = list_live_catalog_timeline(params=_params(), owner_id=7)

    assert result.total == 1
    assert captured["owner_id"] == 7
    assert captured["params"]["limit"] == 20


@pytest.mark.parametrize("flag", ["hidden_from_default_timeline", "user_hidden_from_timeline"])
def test_detail_read_without_hidden_suppresses_a_hidden_session(tmp_path, monkeypatch, flag):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'hidden.db'}")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    with LiveSession() as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.add(
            LiveSessionCatalog(
                session_id=session_id,
                provider="claude",
                environment="production",
                project="longhouse",
                device_id="cinder",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                primary_thread_id=thread_id,
                created_at=now,
                updated_at=now,
                **{flag: 1},
            )
        )
        db.add(
            LiveSessionRow(
                session_id=session_id,
                owner_id="1",
                provider="claude",
                device_id="cinder",
                state="running",
                started_at=now,
                last_seen_at=now,
                updated_at=now,
            )
        )
        _add_live_kernel(db, session_id=session_id, thread_id=thread_id, now=now, provider="claude")
        db.commit()
    monkeypatch.setattr(
        live_catalog_timeline,
        "shadow_session_state_snapshot",
        lambda session_id, *, owner_id: store.read_shadow_session_state(session_id=session_id, owner_id=owner_id),
    )

    hidden, _alias, _seq = read_live_catalog_session(session_id, owner_id=1, include_hidden=False)
    shown, _alias, _seq = read_live_catalog_session(session_id, owner_id=1, include_hidden=True)

    assert hidden is None, "the timeline stream must not push a hidden session"
    assert shown is not None and shown.id == session_id


def test_canonical_detail_projects_truncated_heads_as_no_state_evidence(monkeypatch):
    session_id = str(uuid4())
    snapshot = {
        "found": True,
        "commit_seq": "23",
        "observed_at": datetime.now(timezone.utc).isoformat(),
        "legacy_facts": {"session": {"session_id": session_id}},
        "heads": [{"family": "activity"}] * 3,
        "heads_truncated": True,
    }
    seen = {}

    def project(facts, *, observed_at, canonical_heads, commit_seq):
        seen["heads"] = canonical_heads
        return SimpleNamespace(model_copy=lambda update: SimpleNamespace(**update))

    monkeypatch.setattr(live_catalog_timeline, "shadow_session_state_snapshot", lambda *_args, **_kwargs: snapshot)
    monkeypatch.setattr(live_catalog_timeline, "project_catalog_session_facts", project)

    read_live_catalog_session(session_id, owner_id=3)

    assert seen["heads"] == [], "a truncated head set is no evidence, never a partial one"


def test_one_over_limit_session_degrades_only_its_own_card(tmp_path, caplog):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    ids = [uuid4(), uuid4()]
    with LiveSession() as db:
        for index, session_id in enumerate(ids):
            thread_id = uuid4()
            db.add(
                LiveSessionCatalog(
                    session_id=str(session_id),
                    provider="codex",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    cwd="/workspace/longhouse",
                    started_at=now - timedelta(minutes=index),
                    last_activity_at=now - timedelta(minutes=index),
                    user_messages=1,
                    summary_title=f"Session {index}",
                    primary_thread_id=str(thread_id),
                    created_at=now,
                    updated_at=now,
                )
            )
            db.add(
                LiveTimelineCard(
                    session_id=str(session_id),
                    provider="codex",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    cwd="/workspace/longhouse",
                    started_at=now - timedelta(minutes=index),
                    last_activity_at=now - timedelta(minutes=index),
                    summary_title=f"Session {index}",
                    first_user_message_preview=f"Session {index}",
                    user_messages=1,
                    archive_state="legacy_hot",
                    derived_state="current",
                    parser_revision="test",
                    updated_at=now,
                )
            )
            _add_live_kernel(db, session_id=session_id, thread_id=thread_id, now=now)
        db.commit()
        snapshot = _snapshot(db, _params())

    overflowing = next(row for row in snapshot["rows"] if row["facts"]["catalog"]["session_id"] == str(ids[1]))
    overflowing["heads_truncated"] = True
    overflowing["heads"] = [{"family": "activity", "bogus": True}] * 300

    with caplog.at_level("WARNING", logger="zerg.services.live_catalog_timeline"):
        response = project_catalog_timeline_snapshot(snapshot)

    assert str(ids[1]) in caplog.text, "operators must see which session overflowed"
    by_id = {card.head.id: card for card in response.sessions}
    assert set(by_id) == {str(ids[0]), str(ids[1])}, "the healthy session must still be served"
    degraded = by_id[str(ids[1])].head
    assert degraded.timeline_card.status.label == "Activity unknown"
    assert degraded.session_state.control.actions.send_input.state == "unavailable"


def _add_live_kernel(
    db,
    *,
    session_id,
    thread_id,
    now,
    provider="codex",
    control_plane="codex_app_server",
    acquisition_kind="spawned_control",
    connection_state="attached",
    can_send=1,
    can_tail=1,
    can_resume=1,
):
    run_id = str(uuid4())
    db.add(
        LiveSessionThread(
            id=str(thread_id),
            session_id=str(session_id),
            provider=provider,
            branch_kind="root",
            is_primary=1,
            created_at=now,
            updated_at=now,
        )
    )
    db.add(
        LiveSessionRun(
            id=run_id,
            thread_id=str(thread_id),
            provider=provider,
            launch_origin="longhouse_spawned" if acquisition_kind != "observe_only" else "external_adopted",
            started_at=now,
        )
    )
    db.add(
        LiveSessionConnection(
            run_id=run_id,
            control_plane=control_plane,
            acquisition_kind=acquisition_kind,
            state=connection_state,
            can_send_input=can_send,
            can_interrupt=can_send,
            can_terminate=can_send,
            can_tail_output=can_tail,
            can_resume=can_resume,
            acquired_at=now,
            last_health_at=now,
        )
    )
    return run_id


def test_live_catalog_timeline_lists_card_and_runtime_without_archive(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = uuid4()
    thread_id = uuid4()
    with LiveSession() as db:
        db.add(
            LiveSessionCatalog(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                project="longhouse",
                device_id="cinder",
                device_name="Cinder",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                assistant_messages=2,
                tool_calls=3,
                summary_title="Storage isolation",
                title_last_error="TimeoutError",
                primary_thread_id=str(thread_id),
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveTimelineCard(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                project="longhouse",
                device_id="cinder",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                summary_title="Storage isolation",
                first_user_message_preview="Fix the database",
                user_messages=1,
                assistant_messages=2,
                tool_calls=3,
                archive_state="legacy_hot",
                derived_state="current",
                parser_revision="test",
                updated_at=now,
            )
        )
        db.add(
            LiveRuntimeState(
                runtime_key="codex:test",
                session_id=session_id,
                provider="codex",
                device_id="cinder",
                phase="thinking",
                phase_source="bridge",
                last_runtime_signal_at=now,
                last_live_at=now,
                timeline_anchor_at=now,
                freshness_expires_at=now + timedelta(minutes=1),
                runtime_version=4,
                updated_at=now,
            )
        )
        _add_live_kernel(db, session_id=session_id, thread_id=thread_id, now=now)
        db.commit()

        response = project_catalog_timeline_snapshot(_snapshot(db, _params()))

    assert response.total == 1
    assert response.has_real_sessions is True
    [card] = response.sessions
    assert card.thread_id == str(thread_id)
    assert card.head.id == str(session_id)
    assert card.head.timeline_title == "Fix the database"
    assert card.head.title_state == "degraded"
    assert card.head.title_source == "prompt"
    assert card.head.runtime_phase is None
    assert card.head.runtime_display.state is None
    assert card.head.timeline_card.status.label == "Activity unknown"
    assert card.head.user_messages == 1
    assert card.head.capabilities.staleness_reason == "control_unknown"
    assert card.head.session_state.mode == "helm"
    assert card.head.capabilities.observe_only is False
    assert card.head.session_state.control.actions.send_input.state == "unavailable"
    assert card.head.session_state.control.actions.resume.state == "unavailable"


def test_catalog_delegation_reaches_canonical_timeline_and_detail(tmp_path, monkeypatch):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'delegation-canonical.db'}")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc).replace(microsecond=0)
    cases = {
        "pending": {"count": 2, "kinds": {"subagent": 1, "shell": 1}},
        "empty": {"count": 0, "kinds": {}},
        "absent": None,
    }
    session_ids = {name: str(uuid4()) for name in cases}
    run_ids: dict[str, str] = {}

    with LiveSession() as db:
        db.add_all(
            [
                LiveUser(id=1, email="owner@example.com", is_active=True),
                LiveUser(id=2, email="other@example.com", is_active=True),
            ]
        )
        for name, _delegation in cases.items():
            session_id = session_ids[name]
            thread_id = str(uuid4())
            db.add(
                LiveSessionCatalog(
                    session_id=session_id,
                    provider="claude",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    device_name="Cinder",
                    cwd="/workspace/longhouse",
                    started_at=now,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    summary_title=name,
                    first_user_message_preview="Wait for the background work",
                    primary_thread_id=thread_id,
                    launch_actor="human_shell",
                    launch_surface="terminal",
                    created_at=now,
                    updated_at=now,
                )
            )
            db.add(
                LiveTimelineCard(
                    session_id=session_id,
                    provider="claude",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    cwd="/workspace/longhouse",
                    started_at=now,
                    last_activity_at=now,
                    summary_title=name,
                    first_user_message_preview="Wait for the background work",
                    user_messages=1,
                    assistant_messages=1,
                    archive_state="legacy_hot",
                    derived_state="current",
                    parser_revision="test",
                    updated_at=now,
                )
            )
            db.add(
                LiveSessionRow(
                    session_id=session_id,
                    owner_id="1",
                    provider="claude",
                    device_id="cinder",
                    state="running",
                    started_at=now,
                    last_seen_at=now,
                    updated_at=now,
                )
            )
            run_ids[name] = _add_live_kernel(
                db,
                session_id=session_id,
                thread_id=thread_id,
                now=now,
                provider="claude",
            )
        db.commit()

    applied = store.apply_session_runtime(
        events=[
            RuntimeEventIngest(
                runtime_key=f"claude:{name}",
                session_id=session_ids[name],
                run_id=run_ids[name],
                provider="claude",
                device_id="cinder",
                source="claude_hook",
                kind="phase_signal",
                phase="idle",
                occurred_at=now,
                freshness_ms=60_000,
                dedupe_key=f"delegation-{name}",
                payload={"delegation": delegation} if delegation is not None else {},
            )
            for name, delegation in cases.items()
        ]
    )
    assert applied["delegation_facts"] == {"promoted": 2}

    monkeypatch.setattr(
        live_catalog_timeline,
        "canonical_timeline_snapshot",
        lambda params, *, owner_id, single_attempt=False: store.list_session_timeline(
            **params,
            owner_id=owner_id,
            include_state_heads=True,
        ),
    )
    monkeypatch.setattr(
        live_catalog_timeline,
        "shadow_session_state_snapshot",
        lambda session_id, *, owner_id: store.read_shadow_session_state(session_id=session_id, owner_id=owner_id),
    )

    timeline = list_live_catalog_timeline(params=_params(days_back=1), owner_id=1)
    cards = {card.head.id: card.head for card in timeline.sessions}
    assert set(cards) == set(session_ids.values())

    pending = cards[session_ids["pending"]].session_state
    empty = cards[session_ids["empty"]].session_state
    absent = cards[session_ids["absent"]].session_state
    assert pending.activity.state == "quiescent"
    assert pending.delegation.state == "pending"
    assert pending.delegation.count == 2
    assert pending.presentation.primary.key == "delegated_work"
    assert pending.working_set == "open"
    assert empty.delegation.state == "none"
    assert empty.presentation.primary.key == "idle"
    assert absent.delegation.state == "unknown"
    assert absent.presentation.primary.key == "idle"

    detail, _provider_alias, _commit_seq = read_live_catalog_session(session_ids["pending"], owner_id=1)
    assert detail is not None
    assert detail.session_state.delegation.state == "pending"
    assert detail.session_state.presentation.primary.key == "delegated_work"
    wrong_owner, _provider_alias, _commit_seq = read_live_catalog_session(session_ids["pending"], owner_id=2)
    assert wrong_owner is None
    engine.dispose()


def test_failed_matching_anchor_and_summary_fall_back_to_project_title():
    now = datetime.now(timezone.utc)
    session = LiveSessionCatalog(
        session_id=str(uuid4()),
        provider="cursor",
        environment="development",
        project="cursor-workspace-di-source",
        started_at=now,
        summary_title="Wait quietly. Do not call any…",
        anchor_title="Wait quietly. Do not call any…",
        title_last_error="TimeoutError",
    )
    card = LiveTimelineCard(
        session_id=session.session_id,
        provider="cursor",
        environment="development",
        project=session.project,
        started_at=now,
        summary_title=session.summary_title,
    )

    assert live_catalog_timeline._title(session, card) == "cursor-workspace-di-source · Empty session"
    assert live_catalog_timeline._title_state(session, card) == "awaiting_input"
    assert live_catalog_timeline._title_source(session, card) == "project"


def test_accepted_console_prompt_titles_an_empty_session_before_transcript(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'console-prompt-title.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    receipt_id = str(uuid4())
    prompt = "Repair the Console title"
    with LiveSession() as db:
        db.add(
            LiveSessionCatalog(
                session_id=session_id,
                provider="codex",
                origin_kind="console",
                environment="local",
                project="zerg",
                started_at=now,
                last_activity_at=now,
                user_messages=0,
                assistant_messages=0,
                tool_calls=0,
                hidden_from_default_timeline=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveSessionInputReceipt(
                id=receipt_id,
                owner_id=1,
                session_id=session_id,
                thread_id=thread_id,
                provider="codex",
                device_id="cinder",
                origin="user",
                client_request_id="console-request",
                intent="send",
                status="queued",
                text=prompt,
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveConsoleTurn(
                id=str(uuid4()),
                session_id=session_id,
                thread_id=thread_id,
                receipt_id=receipt_id,
                origin="user",
                state="completed",
                provider="codex",
                device_id="cinder",
                cwd="/workspace/zerg",
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

    facts = CatalogStore(engine).read_session(session_id=session_id, owner_id=None)["facts"]
    response = project_catalog_session_facts(facts, observed_at=now)

    assert facts["console_prompt_preview"] == prompt
    assert response.timeline_title == prompt
    assert response.title_state == "pending"
    assert response.title_source == "prompt"
    assert response.first_user_message is None
    assert response.hidden_from_default_timeline is True
    engine.dispose()


def test_summary_never_establishes_title_readiness_or_provenance():
    now = datetime.now(timezone.utc)
    session = LiveSessionCatalog(
        session_id=str(uuid4()),
        provider="codex",
        environment="development",
        project="longhouse",
        started_at=now,
        summary_title="Drifting summary",
        first_user_message_preview="Fix the title authority",
        user_messages=1,
    )
    card = LiveTimelineCard(
        session_id=session.session_id,
        provider=session.provider,
        environment=session.environment,
        project=session.project,
        started_at=now,
        summary_title=session.summary_title,
        first_user_message_preview=session.first_user_message_preview,
        user_messages=1,
    )

    assert live_catalog_timeline._title_projection(session, card) == (
        "Fix the title authority",
        "pending",
        "prompt",
    )


def test_trusted_anchor_is_ready_even_without_first_message_preview():
    now = datetime.now(timezone.utc)
    session = LiveSessionCatalog(
        session_id=str(uuid4()),
        provider="claude",
        environment="development",
        project="longhouse",
        started_at=now,
        summary_title="New drifting summary",
        anchor_title="Stable generated title",
        user_messages=1,
    )
    card = LiveTimelineCard(
        session_id=session.session_id,
        provider=session.provider,
        environment=session.environment,
        project=session.project,
        started_at=now,
        summary_title=session.summary_title,
        user_messages=1,
    )

    assert live_catalog_timeline._title_projection(session, card) == (
        "Stable generated title",
        "ready",
        "ai",
    )


def test_timeline_uses_live_canary_provenance_over_cursor_storage_facts(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'canary-storage.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    canary_id = str(uuid4())
    human_id = str(uuid4())

    with LiveSession() as db:
        for session_id, origin_kind, hidden, environment, project in (
            (canary_id, "test_or_canary", 1, "development", "managed-local"),
            (human_id, None, 0, "development", "longhouse"),
        ):
            db.add(
                LiveSessionCatalog(
                    session_id=session_id,
                    provider="cursor",
                    environment=environment,
                    project=project,
                    device_id="provider-factory-resume" if session_id == canary_id else "cinder",
                    started_at=now,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    origin_kind=origin_kind,
                    hidden_from_default_timeline=hidden,
                    launch_actor="automation" if origin_kind else "human_shell",
                    launch_surface="test" if origin_kind else "terminal",
                    created_at=now,
                    updated_at=now,
                )
            )
            db.add(
                LiveTimelineCard(
                    session_id=session_id,
                    provider="cursor",
                    environment=environment,
                    project=project,
                    device_id="provider-factory-resume" if session_id == canary_id else "cinder",
                    started_at=now,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    origin_kind=origin_kind,
                    hidden_from_default_timeline=hidden,
                    launch_actor="automation" if origin_kind else "human_shell",
                    launch_surface="test" if origin_kind else "terminal",
                    archive_state="current",
                    parser_revision="test",
                    updated_at=now,
                )
            )
            db.add(
                StorageSession(
                    session_id=session_id,
                    tenant_id="default",
                    owner_id="42",
                    provider="cursor",
                    environment="local",
                    machine_id="provider-factory-resume" if session_id == canary_id else "cinder",
                    project="cursor_store",
                    started_at=now,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    origin_kind="cursor_store",
                    hidden_from_default_timeline=0,
                    commit_seq=1,
                    created_at=now,
                    updated_at=now,
                )
            )
        db.commit()

        snapshot = _snapshot(db, _params(provider="cursor", include_test=True, include_automation=False))

    assert snapshot["total"] == 1
    assert [row["facts"]["catalog"]["session_id"] for row in snapshot["rows"]] == [human_id]


def test_default_timeline_hides_provider_proof_rows_with_bad_legacy_provenance(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'provider-proof-filter.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    proof_id = str(uuid4())
    human_id = str(uuid4())

    with LiveSession() as db:
        for session_id, machine_id, prompt in (
            (
                proof_id,
                "provider-factory-resume",
                "Reply with exactly LH_CODEX_CONSOLE_5bc00d062a0444ea8450f0a3ff822a45 and nothing else.",
            ),
            (human_id, "cinder", "Fix the timeline filtering bug"),
        ):
            db.add(
                StorageSession(
                    session_id=session_id,
                    tenant_id="default",
                    owner_id="42",
                    provider="codex",
                    environment="local",
                    machine_id=machine_id,
                    project="longhouse",
                    started_at=now,
                    last_activity_at=now,
                    first_user_message_preview=prompt,
                    user_messages=1,
                    assistant_messages=1,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    origin_kind="console" if session_id == proof_id else None,
                    hidden_from_default_timeline=0,
                    launch_actor="user" if session_id == proof_id else "human_shell",
                    launch_surface="test" if session_id == proof_id else "terminal",
                    commit_seq=1,
                    created_at=now,
                    updated_at=now,
                )
            )
        db.commit()

        default_snapshot = _snapshot(db, _params())
        debug_snapshot = _snapshot(db, _params(include_test=True, include_automation=True))

    default_storage = CatalogStore(engine).list_storage_sessions(
        owner_id="42",
        before_last_activity_at=None,
        before_session_id=None,
        project=None,
        provider=None,
        include_test=False,
        limit=20,
    )
    debug_storage = CatalogStore(engine).list_storage_sessions(
        owner_id="42",
        before_last_activity_at=None,
        before_session_id=None,
        project=None,
        provider=None,
        include_test=True,
        limit=20,
    )
    assert default_snapshot["total"] == 1
    assert default_snapshot["rows"][0]["facts"]["catalog"]["session_id"] == human_id
    assert debug_snapshot["total"] == 2
    assert [row["session_id"] for row in default_storage["sessions"]] == [human_id]
    # include_test broadens only the environment axis. Provider-proof
    # automation still requires the explicit automation/debug scope.
    assert [row["session_id"] for row in debug_storage["sessions"]] == [human_id]


def test_include_test_timeline_and_storage_never_promote_worker_primary(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'test-worker-filter.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    ordinary_id = str(uuid4())
    worker_id = str(uuid4())

    with LiveSession() as db:
        for session_id, branch_kind in ((ordinary_id, "root"), (worker_id, "subagent")):
            db.add(
                StorageSession(
                    session_id=session_id,
                    tenant_id="default",
                    owner_id="42",
                    provider="cursor",
                    environment="test",
                    machine_id="cinder",
                    project="longhouse",
                    started_at=now,
                    last_activity_at=now,
                    first_user_message_preview="Inspect test behavior",
                    user_messages=1,
                    assistant_messages=1,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    hidden_from_default_timeline=1,
                    launch_actor="human_shell",
                    launch_surface="terminal",
                    commit_seq=1,
                    created_at=now,
                    updated_at=now,
                )
            )
            db.add(
                LiveSessionThread(
                    id=str(uuid4()),
                    session_id=session_id,
                    provider="cursor",
                    device_id="cinder",
                    cwd="/workspace/longhouse",
                    branch_kind=branch_kind,
                    is_primary=1,
                    created_at=now,
                    updated_at=now,
                )
            )
        db.commit()

        snapshot = _snapshot(db, _params(include_test=True, include_automation=False, hide_autonomous=False))

    storage = CatalogStore(engine).list_storage_sessions(
        owner_id="42",
        before_last_activity_at=None,
        before_session_id=None,
        project=None,
        provider=None,
        include_test=True,
        limit=20,
    )
    assert [row["facts"]["catalog"]["session_id"] for row in snapshot["rows"]] == [ordinary_id]
    assert [row["session_id"] for row in storage["sessions"]] == [ordinary_id]


def test_empty_human_helm_enters_open_only_with_fresh_exact_attachment(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'empty-open.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc).replace(microsecond=0)

    def add_empty_helm(
        db,
        *,
        hidden: int,
        attached: bool,
        primary_thread: bool = True,
        connection_state: str | None = None,
    ):
        session_id = str(uuid4())
        thread_id = str(uuid4())
        run_id = str(uuid4())
        connection_id = str(uuid4())
        lease_generation = str(uuid4())
        actor = "automation" if hidden else "human_shell"
        surface = "test" if hidden else "terminal"
        origin_kind = "test_or_canary" if hidden else None
        db.add(
            LiveSessionCatalog(
                session_id=session_id,
                provider="codex",
                environment="test" if hidden else "development",
                project="longhouse",
                device_id="cinder",
                started_at=now,
                last_activity_at=now,
                primary_thread_id=thread_id if primary_thread else None,
                launch_actor=actor,
                launch_surface=surface,
                origin_kind=origin_kind,
                hidden_from_default_timeline=hidden,
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveTimelineCard(
                session_id=session_id,
                provider="codex",
                environment="test" if hidden else "development",
                project="longhouse",
                device_id="cinder",
                started_at=now,
                last_activity_at=now,
                archive_state="pending",
                launch_actor=actor,
                launch_surface=surface,
                origin_kind=origin_kind,
                hidden_from_default_timeline=hidden,
                parser_revision="test",
                updated_at=now,
            )
        )
        db.add(
            LiveSessionThread(
                id=thread_id,
                session_id=session_id,
                provider="codex",
                branch_kind="root",
                is_primary=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveSessionRun(
                id=run_id,
                thread_id=thread_id,
                provider="codex",
                launch_origin="longhouse_spawned",
                started_at=now,
            )
        )
        conn_row = LiveSessionConnection(
            run_id=run_id,
            adapter_connection_id=connection_id,
            lease_generation=lease_generation,
            control_plane="codex_app_server",
            acquisition_kind="spawned_control",
            state=connection_state or ("attached" if attached else "detached"),
            can_send_input=1,
            can_interrupt=1,
            can_terminate=1,
            can_tail_output=1,
            can_resume=1,
            acquired_at=now,
            last_health_at=now,
        )
        if attached:
            value = {
                "authority_class": "provider_control",
                "provider": "codex",
                "session_id": session_id,
                "run_id": run_id,
                "connection_id": connection_id,
                "lease_generation": lease_generation,
                "granted_operations": ["interrupt", "send_input", "terminate"],
                "state": "attached",
                "terminal_attached": True,
                "lease_ttl_ms": 60_000,
                "source": "provider_control",
                "observed_at": now.isoformat(),
            }
            conn_row.control_source = "provider_control"
            conn_row.control_state = "attached"
            conn_row.control_observed_at = now.replace(tzinfo=None)
            conn_row.control_lease_ttl_ms = 60_000
            conn_row.control_terminal_attached = 1
            conn_row.control_granted_ops_json = json.dumps(["interrupt", "send_input", "terminate"])
            conn_row.control_evidence_hash = canonical_evidence_hash(value)
            conn_row.control_valid_until = (now + timedelta(milliseconds=60_000)).replace(tzinfo=None)
        db.add(conn_row)
        return session_id

    with LiveSession() as db:
        # A launch can publish canonical run/control heads before the catalog
        # primary-thread backfill lands. The open-session predicate must follow
        # the durable root thread instead of dropping this valid empty Helm.
        attached_human_id = add_empty_helm(db, hidden=0, attached=True, primary_thread=False)
        # The mutable connection row can lag the canonical control head; the
        # latter still admits this empty Helm to the default timeline.
        stale_connection_id = add_empty_helm(
            db,
            hidden=0,
            attached=True,
            connection_state="detached",
        )
        add_empty_helm(db, hidden=0, attached=False)
        add_empty_helm(db, hidden=1, attached=True)
        db.commit()

        snapshot = _snapshot(db, _params(include_test=True, include_automation=True))
        assert snapshot["total"] == 2
        assert {row["facts"]["catalog"]["session_id"] for row in snapshot["rows"]} == {attached_human_id, stale_connection_id}
        for session_id in (attached_human_id, stale_connection_id):
            row = next(item for item in snapshot["rows"] if item["facts"]["catalog"]["session_id"] == session_id)
            _seq, typed_heads = read_typed_session_heads(db.connection(), session_id=session_id)
            row["heads"] = typed_heads
            row["heads_truncated"] = False
        response = project_catalog_timeline_snapshot(snapshot)
        attached_response = next(card for card in response.sessions if card.head.id == attached_human_id)
        assert attached_response.head.session_state.control is not None, attached_response.head.session_state.model_dump()
        assert attached_response.head.session_state.control.terminal_attached is True, attached_response.head.session_state.model_dump()
        assert attached_response.head.session_state.working_set == "open"
        stale_response = next(card for card in response.sessions if card.head.id == stale_connection_id)
        assert stale_response.head.session_state.control is not None, stale_response.head.session_state.model_dump()
        assert stale_response.head.session_state.control.terminal_attached is True, stale_response.head.session_state.model_dump()
        assert stale_response.head.session_state.working_set == "open"

        for conn_row in (
            db.query(LiveSessionConnection)
            .join(LiveSessionRun, LiveSessionRun.id == LiveSessionConnection.run_id)
            .join(LiveSessionThread, LiveSessionThread.id == LiveSessionRun.thread_id)
            .filter(LiveSessionThread.session_id.in_((attached_human_id, stale_connection_id)))
        ):
            conn_row.control_observed_at = (now - timedelta(minutes=2)).replace(tzinfo=None)
            conn_row.control_valid_until = (now - timedelta(minutes=1)).replace(tzinfo=None)
        db.commit()
        expired = _snapshot(db, _params(include_test=True, include_automation=True))
        assert expired["total"] == 0


def test_live_catalog_timeline_does_not_render_path_preview_as_title():
    now = datetime.now(timezone.utc)
    path = "/Users/davidrose/git/obsidian_vault/AI-Sessions/2026-08-14-provider-factory-audit.md"
    session = LiveSessionCatalog(
        session_id=str(uuid4()),
        provider="claude",
        environment="production",
        project="longhouse",
        user_messages=1,
        assistant_messages=1,
        summary_title=path,
        anchor_title=path,
        updated_at=now,
    )
    card = LiveTimelineCard(
        session_id=session.session_id,
        provider="claude",
        environment="production",
        project="longhouse",
        first_user_message_preview=path,
        user_messages=1,
        assistant_messages=1,
        updated_at=now,
    )

    assert live_catalog_timeline._title(session, card) == "longhouse"


def test_user_hide_updates_legacy_live_timeline_card_projection(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'user-hide-card.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = uuid4()
    with LiveSession() as db:
        db.add(LiveUser(id=1, email="owner@user-hide-card.test", provider="test", is_active=True))
        db.add(
            LiveSessionRow(
                session_id=str(session_id),
                owner_id="1",
                provider="codex",
                started_at=now,
                last_seen_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveSessionCatalog(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                project="longhouse",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveTimelineCard(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                project="longhouse",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                archive_state="legacy_hot",
                derived_state="current",
                parser_revision="test",
                updated_at=now,
            )
        )
        db.commit()

    store = CatalogStore(engine)
    hidden = store.update_session_preferences(
        session_id=str(session_id),
        owner_id=1,
        notification_muted=None,
        user_hidden_from_timeline=True,
        observed_at=now,
    )
    assert hidden["preferences"]["user_hidden_from_timeline"] is True
    with LiveSession() as db:
        assert _snapshot(db, _params())["total"] == 0

    restored = store.update_session_preferences(
        session_id=str(session_id),
        owner_id=1,
        notification_muted=None,
        user_hidden_from_timeline=False,
        observed_at=now + timedelta(seconds=1),
    )
    assert restored["preferences"]["user_hidden_from_timeline"] is False
    with LiveSession() as db:
        assert _snapshot(db, _params())["total"] == 1


def test_live_catalog_question_preserves_opened_at_and_needs_answer(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live-question.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc).replace(microsecond=0)
    opened_at = now - timedelta(seconds=20)
    session_id = uuid4()
    interaction_id = uuid4()
    with LiveSession() as db:
        db.add_all(
            [
                LiveSessionCatalog(
                    session_id=str(session_id),
                    provider="codex",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    started_at=now - timedelta(minutes=2),
                    last_activity_at=now,
                    created_at=now,
                    updated_at=now,
                ),
                LiveTimelineCard(
                    session_id=str(session_id),
                    provider="codex",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    started_at=now - timedelta(minutes=2),
                    last_activity_at=now,
                    archive_state="pending",
                    derived_state="current",
                    parser_revision="test",
                    updated_at=now,
                ),
                LiveInteractionRequest(
                    id=str(interaction_id),
                    session_id=str(session_id),
                    runtime_key=f"codex:{session_id}",
                    provider="codex",
                    request_key=f"codex:{session_id}:question-1",
                    kind="structured_question",
                    status="pending",
                    can_respond=1,
                    projection_json={"summary": "Choose a migration path"},
                    occurred_at=opened_at,
                    last_seen_at=now,
                    expires_at=now + timedelta(minutes=5),
                ),
            ]
        )
        db.commit()

    snapshot = CatalogStore(engine).read_session(session_id=str(session_id))
    response = project_catalog_session_facts(
        snapshot["facts"],
        observed_at=datetime.fromisoformat(snapshot["observed_at"]),
    )

    pending = response.session_state.pending_interaction
    assert pending is not None
    assert pending.id == str(interaction_id)
    assert pending.kind == "question"
    assert pending.opened_at == opened_at
    assert response.session_state.presentation.primary is not None
    assert response.session_state.presentation.primary.key == "needs_answer"
    assert response.session_state.presentation.primary.observed_at == opened_at


def test_storage_v2_untitled_session_uses_first_prompt_as_pending_fallback(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'storage-title.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = uuid4()
    with LiveSession() as db:
        db.add(
            StorageSession(
                session_id=str(session_id),
                tenant_id="tenant-a",
                owner_id="1",
                provider="codex",
                environment="production",
                machine_id="cinder",
                project="longhouse",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                first_user_message_preview="[Image #1]\n\nRepair storage titles without an AI queue",
                transcript_revision=1,
                raw_state="durable",
                render_state="ready",
                commit_seq=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

        response = project_catalog_timeline_snapshot(_snapshot(db, _params()))

    [card] = response.sessions
    assert card.head.timeline_title == "Repair storage titles without an AI…"
    assert card.head.summary_title == "Repair storage titles without an AI…"
    assert card.head.anchor_title is None
    assert card.head.title_state == "pending"
    assert card.head.title_source == "prompt"


def test_a_stored_transcript_with_no_message_or_call_stays_out_of_history(tmp_path):
    # 2026-12-04: 1,392 dogfood History rows were empty files and Claude's
    # summary-only stubs, admitted because a transcript was stored at all.
    engine = make_live_engine(f"sqlite:///{tmp_path / 'empty-history.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    rows = {"empty": {}, "said": {"user_messages": 1}, "worked": {"tool_calls": 2}}
    with LiveSession() as db:
        for name, counts in rows.items():
            db.add(
                StorageSession(
                    session_id=f"00000000-0000-4000-8000-00000000000{len(name)}",
                    tenant_id="tenant-a",
                    owner_id="1",
                    provider="claude",
                    environment="production",
                    machine_id="cinder",
                    started_at=now,
                    last_activity_at=now,
                    transcript_revision=3,
                    raw_state="durable",
                    render_state="ready",
                    commit_seq=1,
                    created_at=now,
                    updated_at=now,
                    **counts,
                )
            )
        db.commit()
        shown = project_catalog_timeline_snapshot(_snapshot(db, _params(hide_autonomous=False)))
    assert sorted(card.head.id for card in shown.sessions) == [
        "00000000-0000-4000-8000-000000000004",
        "00000000-0000-4000-8000-000000000006",
    ]


def test_storage_only_session_can_be_archived_and_restored_by_its_owner(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'storage-preferences.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = uuid4()
    with LiveSession() as db:
        db.add_all(
            [
                LiveUser(id=1, email="owner@storage-preferences.test", provider="test", is_active=True),
                LiveUser(id=2, email="other@storage-preferences.test", provider="test", is_active=True),
            ]
        )
        db.add(
            StorageSession(
                session_id=str(session_id),
                tenant_id="tenant-a",
                owner_id="1",
                provider="claude",
                environment="production",
                machine_id="cinder",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                transcript_revision=1,
                raw_state="durable",
                render_state="ready",
                commit_seq=1,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

    store = CatalogStore(engine)
    refused = store.update_session_preferences(
        session_id=str(session_id),
        owner_id=2,
        notification_muted=True,
        user_hidden_from_timeline=True,
        observed_at=now,
    )
    assert refused["found"] is False
    with LiveSession() as db:
        visible = project_catalog_timeline_snapshot(_snapshot(db, _params()))
        assert [card.head.id for card in visible.sessions] == [str(session_id)]

    store.update_session_preferences(
        session_id=str(session_id),
        owner_id=1,
        notification_muted=True,
        user_hidden_from_timeline=True,
        observed_at=now,
    )
    with LiveSession() as db:
        archived = project_catalog_timeline_snapshot(_snapshot(db, _params()))
        assert archived.sessions == []

    store.update_session_preferences(
        session_id=str(session_id),
        owner_id=1,
        notification_muted=None,
        user_hidden_from_timeline=False,
        observed_at=now + timedelta(seconds=1),
    )
    with LiveSession() as db:
        restored = project_catalog_timeline_snapshot(_snapshot(db, _params()))
        assert [card.head.id for card in restored.sessions] == [str(session_id)]
    facts = store.read_session(session_id=str(session_id), owner_id=1)
    assert facts["facts"]["catalog"]["notification_muted"] is True


def test_dual_live_and_storage_preferences_are_owner_scoped_and_atomic(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'dual-preferences.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = uuid4()
    with LiveSession() as db:
        db.add_all(
            [
                LiveUser(id=1, email="owner@dual-preferences.test", provider="test", is_active=True),
                LiveUser(id=2, email="other@dual-preferences.test", provider="test", is_active=True),
                LiveSessionCatalog(
                    session_id=str(session_id),
                    provider="claude",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    started_at=now,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    primary_thread_id=None,
                    created_at=now,
                    updated_at=now,
                ),
                LiveTimelineCard(
                    session_id=str(session_id),
                    provider="claude",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    started_at=now,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    transcript_revision=1,
                    parser_revision="test",
                    updated_at=now,
                ),
                StorageSession(
                    session_id=str(session_id),
                    tenant_id="tenant-a",
                    owner_id="1",
                    provider="claude",
                    environment="production",
                    machine_id="cinder",
                    project="longhouse",
                    started_at=now,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    transcript_revision=1,
                    raw_state="durable",
                    render_state="ready",
                    commit_seq=1,
                    created_at=now,
                    updated_at=now,
                ),
            ]
        )
        db.commit()

    store = CatalogStore(engine)
    refused = store.update_session_preferences(
        session_id=str(session_id),
        owner_id=2,
        notification_muted=True,
        user_hidden_from_timeline=True,
        observed_at=now,
    )
    assert refused["found"] is False
    with LiveSession() as db:
        live = db.get(LiveSessionCatalog, str(session_id))
        storage = db.get(StorageSession, str(session_id))
        assert bool(live.user_hidden_from_timeline) is False
        assert live.notification_muted is False
        assert storage.user_hidden_from_timeline == 0
        assert storage.notification_muted == 0

    hidden_update = store.update_session_preferences(
        session_id=str(session_id),
        owner_id=1,
        notification_muted=True,
        user_hidden_from_timeline=True,
        observed_at=now,
    )
    assert hidden_update["found"] is True
    with LiveSession() as db:
        hidden = project_catalog_timeline_snapshot(_snapshot(db, _params()))
        assert hidden.sessions == []
        live = db.get(LiveSessionCatalog, str(session_id))
        storage = db.get(StorageSession, str(session_id))
        assert bool(live.user_hidden_from_timeline) is True
        assert storage.user_hidden_from_timeline == 1
        assert live.notification_muted is True
        assert storage.notification_muted == 1

    restored = store.update_session_preferences(
        session_id=str(session_id),
        owner_id=1,
        notification_muted=None,
        user_hidden_from_timeline=False,
        observed_at=now + timedelta(seconds=1),
    )
    assert restored["found"] is True
    with LiveSession() as db:
        visible = project_catalog_timeline_snapshot(_snapshot(db, _params()))
        assert [card.head.id for card in visible.sessions] == [str(session_id)]
        live = db.get(LiveSessionCatalog, str(session_id))
        storage = db.get(StorageSession, str(session_id))
        assert bool(live.user_hidden_from_timeline) is False
        assert storage.user_hidden_from_timeline == 0
        assert live.notification_muted is True
        assert storage.notification_muted == 1


def test_live_catalog_timeline_keeps_runtime_and_control_axes_independent(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'truth-table.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    cases = {
        "Managed idle": (uuid4(), uuid4(), "opencode"),
        "Imported history": (uuid4(), uuid4(), "codex"),
        "Shadow active": (uuid4(), uuid4(), "claude"),
    }

    with LiveSession() as db:
        for title, (session_id, thread_id, provider) in cases.items():
            db.add(
                LiveSessionCatalog(
                    session_id=str(session_id),
                    provider=provider,
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    device_name="Cinder",
                    started_at=now,
                    last_activity_at=now,
                    user_messages=1,
                    assistant_messages=1,
                    summary_title=title,
                    anchor_title=title,
                    primary_thread_id=str(thread_id),
                    created_at=now,
                    updated_at=now,
                )
            )
            db.add(
                LiveTimelineCard(
                    session_id=str(session_id),
                    provider=provider,
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    started_at=now,
                    last_activity_at=now,
                    summary_title=title,
                    user_messages=1,
                    assistant_messages=1,
                    archive_state="legacy_hot",
                    derived_state="current",
                    parser_revision="test",
                    updated_at=now,
                )
            )

        managed_id, managed_thread_id, _ = cases["Managed idle"]
        _add_live_kernel(
            db,
            session_id=managed_id,
            thread_id=managed_thread_id,
            now=now,
            provider="opencode",
            control_plane="opencode_server_bridge",
            connection_state="detached",
        )
        db.add(
            LiveRuntimeState(
                runtime_key="opencode:managed-idle",
                session_id=managed_id,
                provider="opencode",
                device_id="cinder",
                phase="idle",
                phase_source="bridge",
                last_runtime_signal_at=now,
                last_live_at=now,
                timeline_anchor_at=now,
                freshness_expires_at=now + timedelta(minutes=1),
                runtime_version=1,
                updated_at=now,
            )
        )

        shadow_id, shadow_thread_id, _ = cases["Shadow active"]
        _add_live_kernel(
            db,
            session_id=shadow_id,
            thread_id=shadow_thread_id,
            now=now,
            provider="claude",
            control_plane="log_tail",
            acquisition_kind="observe_only",
            can_send=0,
            can_tail=1,
            can_resume=0,
        )
        db.add(
            LiveRuntimeState(
                runtime_key="claude:shadow-active",
                session_id=shadow_id,
                provider="claude",
                device_id="cinder",
                phase="thinking",
                phase_source="hook",
                last_runtime_signal_at=now,
                last_live_at=now,
                timeline_anchor_at=now,
                freshness_expires_at=now + timedelta(minutes=1),
                runtime_version=1,
                updated_at=now,
            )
        )
        db.commit()
        response = project_catalog_timeline_snapshot(_snapshot(db, _params()))

    by_title = {card.head.timeline_title: card.head for card in response.sessions}

    managed = by_title["Managed idle"]
    assert managed.runtime_display.state is None
    assert managed.timeline_card.status.label == "Activity unknown"
    assert managed.session_state.mode == "helm"
    assert managed.capabilities.observe_only is False
    assert managed.capabilities.can_resume is True

    imported = by_title["Imported history"]
    assert imported.runtime_display.state is None
    assert imported.timeline_card.status.label == "Imported"
    assert imported.session_state.mode == "shadow"
    assert imported.capabilities.observe_only is False
    assert imported.capabilities.search_only is True

    shadow = by_title["Shadow active"]
    assert shadow.runtime_display.state is None
    # Being tailed right now: not "Imported", and no live evidence either.
    assert shadow.timeline_card.status.label == "Activity unknown"
    assert shadow.session_state.mode == "shadow"
    assert shadow.capabilities.observe_only is True
    assert shadow.capabilities.can_tail_output is True
    assert shadow.capabilities.can_send_input is False


def test_live_catalog_timeline_does_not_keep_stale_adopted_shell_working(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'stale-pending.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    stale_at = now - timedelta(days=1)
    session_id = uuid4()

    with LiveSession() as db:
        db.add(
            LiveSessionCatalog(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                project="zerg",
                device_id="cinder",
                started_at=stale_at,
                last_activity_at=stale_at,
                user_messages=1,
                created_at=stale_at,
                updated_at=stale_at,
            )
        )
        db.add(
            LiveTimelineCard(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                project="zerg",
                device_id="cinder",
                started_at=stale_at,
                last_activity_at=stale_at,
                user_messages=1,
                archive_state="pending",
                derived_state="current",
                parser_revision="test",
                updated_at=stale_at,
            )
        )
        db.add(
            LiveLaunchReadiness(
                session_id=str(session_id),
                provider="codex",
                device_id="cinder",
                execution_lifetime="live_control",
                state="adopted",
                created_at=stale_at,
                updated_at=stale_at,
            )
        )
        db.commit()
        response = project_catalog_timeline_snapshot(_snapshot(db, _params()))

    [card] = response.sessions
    assert card.head.runtime_display.state is None
    assert card.head.timeline_card.status.label == "Activity unknown"
    assert card.head.capabilities.control_label == "imported"
    assert card.head.capabilities.observe_only is False
    assert card.head.capabilities.staleness_reason == "control_unknown"


def test_live_catalog_timeline_returns_typed_archive_requirement_for_search(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_catalog_schema(engine)
    with pytest.raises(ValueError, match="search_requires_archive"):
        list_live_catalog_timeline(params=_params(query="sqlite"), owner_id=1)


def test_live_catalog_timeline_ignores_search_mode_without_query(tmp_path):
    # mode=hybrid with no query is an ordinary list request; it must not be
    # rejected as a search (regression: web client sends mode without query).
    with pytest.raises(CatalogReadError):
        list_live_catalog_timeline(params=_params(mode="hybrid"), owner_id=None)


def test_live_catalog_machine_list_reuses_bounded_projection(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = uuid4()
    with LiveSession() as db:
        db.add(
            LiveSessionCatalog(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                project="longhouse",
                device_id="cinder",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
            )
        )
        db.add(
            LiveTimelineCard(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                project="longhouse",
                device_id="cinder",
                cwd="/workspace/longhouse",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                archive_state="current",
                derived_state="current",
                parser_revision="test",
            )
        )
        db.commit()
        response = project_catalog_sessions_snapshot(_snapshot(db, _params()))

        assert response.total == 1
        assert response.sessions[0].id == str(session_id)


def test_catalog_only_pending_session_projects_without_a_timeline_card(tmp_path):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'pending.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    session_id = uuid4()
    with LiveSession() as db:
        db.add(
            LiveSessionCatalog(
                session_id=str(session_id),
                provider="codex",
                environment="production",
                device_id="cinder",
                started_at=now,
            )
        )
        db.add(
            LiveLaunchReadiness(
                session_id=str(session_id),
                owner_id="1",
                provider="codex",
                device_id="cinder",
                execution_lifetime="live_control",
                state="pending",
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

    snapshot = CatalogStore(engine).read_session(session_id=str(session_id))
    response = project_catalog_session_facts(
        snapshot["facts"],
        observed_at=datetime.fromisoformat(snapshot["observed_at"]),
    )

    assert response.id == str(session_id)
    # The launch lives on the fact, not on a second top-level spelling of it.
    assert response.session_state.launch is not None
    assert response.session_state.launch.state == "pending"
    assert response.user_messages == 0


def test_supported_operations_reads_fork_capability_rather_than_inferring_it():
    """Branch availability must not be inferred from resume availability.

    A provider build that continues a conversation is not thereby proven able to
    branch one, and a release can gain or lose either surface alone.
    """

    from zerg.services.live_catalog_timeline import _supported_operations

    assert "resume" in _supported_operations("codex")
    assert "resume" in _supported_operations("claude")
    assert "fork_thread" in _supported_operations("codex")
    assert "fork_thread" not in _supported_operations("claude")


def test_branch_lineage_projects_from_the_live_thread_edge():
    """A branch must read as a child before its first ingest.

    The storage-v2 lineage columns do not exist until a session ships, so the
    live thread edge written at create time is the only place a branch's
    parentage lives while the user is watching it start. The served path used to
    return None for both fields regardless.
    """

    from zerg.services.live_catalog_timeline import _continuation_kind
    from zerg.services.live_catalog_timeline import _continued_from_session_id

    branch = {
        "primary_thread": {
            "parent_thread_id": "11111111-1111-4111-8111-111111111111",
            "parent_session_id": "22222222-2222-4222-8222-222222222222",
            "branch_kind": "fork",
        }
    }
    assert _continued_from_session_id(branch) == "22222222-2222-4222-8222-222222222222"
    assert _continuation_kind(branch) == "fork"

    # An ordinary session continues nothing, and "root" is not a continuation
    # kind -- the archive projection makes the same exception, and the two must
    # not disagree about what root means.
    root = {"primary_thread": {"branch_kind": "root"}}
    assert _continued_from_session_id(root) is None
    assert _continuation_kind(root) is None

    # A session whose facts carry no thread at all must not raise.
    assert _continued_from_session_id({}) is None
    assert _continuation_kind({}) is None


def test_branch_lineage_survives_the_first_ingest():
    """A branch reads as a child for its whole life, not only at the start.

    Before its first ship the live thread edge is the only record of parentage;
    afterwards the storage columns exist too. The served projection reads the
    live edge in both windows, so the relationship cannot blink out at the exact
    moment a branch produces its first output.
    """

    from zerg.services.live_catalog_timeline import _continuation_kind
    from zerg.services.live_catalog_timeline import _continued_from_session_id

    edge = {
        "primary_thread": {
            "parent_thread_id": "11111111-1111-4111-8111-111111111111",
            "parent_session_id": "22222222-2222-4222-8222-222222222222",
            "branch_kind": "fork",
        }
    }
    before_ingest = (_continued_from_session_id(edge), _continuation_kind(edge))

    # Ingest adds transcript-derived facts alongside the same thread row; it
    # does not rewrite the edge that create time established.
    after_ingest = dict(edge)
    after_ingest["latest_run"] = {"id": "33333333-3333-4333-8333-333333333333"}
    after_ingest["transcript_coordinates"] = {"last_append_at": "2026-08-30T00:00:00Z"}

    assert (_continued_from_session_id(after_ingest), _continuation_kind(after_ingest)) == before_ingest
    assert before_ingest == ("22222222-2222-4222-8222-222222222222", "fork")


def _title_catalog(tmp_path, rows):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'title-search.db'}")
    initialize_catalog_schema(engine)
    now = datetime.now(timezone.utc)
    session_ids = {}
    with make_sessionmaker(engine)() as db:
        for name, overrides in rows.items():
            session_id = str(uuid4())
            session_ids[name] = session_id
            values = {
                "session_id": session_id,
                "tenant_id": "test-tenant",
                "owner_id": "1",
                "provider": "claude",
                "environment": "production",
                "machine_id": "test-machine",
                "project": "longhouse",
                "started_at": now,
                "last_activity_at": now,
                "user_messages": 1,
                "anchor_title": "Resolve concurrent OAuth refresh races",
                "summary_title": "Resolve concurrent OAuth refresh races",
                "first_user_message_preview": "Two browser tabs invalidate each other's refresh tokens.",
                "launch_actor": "human_shell",
                "launch_surface": "terminal",
                "commit_seq": 1,
                "created_at": now,
                "updated_at": now,
            }
            values.update(overrides)
            db.add(StorageSession(**values))
        db.commit()
    return CatalogStore(engine), session_ids


def _title_matches(store, query="OAuth", **overrides):
    params = {
        "project": None,
        "provider": None,
        "environment": None,
        "include_test": False,
        "hide_autonomous": True,
        "include_automation": False,
        "device_id": None,
        "days_back": None,
        "limit": 20,
        "offset": 0,
        "owner_id": 1,
        "title_query": query,
    }
    params.update(overrides)
    return store.list_session_timeline(**params)["matches"]


def test_session_title_search_finds_non_transcript_words_and_current_title_updates(tmp_path):
    store, ids = _title_catalog(tmp_path, {"oauth": {}})
    hits = _title_matches(store, "oAuTh races")
    assert [hit["session_id"] for hit in hits] == [ids["oauth"]]
    assert hits[0]["title"] == "Resolve concurrent OAuth refresh races"
    assert "search_event_id" not in hits[0]
    assert _title_matches(store, "refresh invalidated") == []

    from sqlalchemy import update

    with store.engine.begin() as connection:
        connection.execute(
            update(StorageSession.__table__)
            .where(StorageSession.__table__.c.session_id == ids["oauth"])
            .values(anchor_title="Repair federated authentication", summary_title="Repair federated authentication")
        )
    assert _title_matches(store, "OAuth") == []
    assert [hit["session_id"] for hit in _title_matches(store, "federated")] == [ids["oauth"]]


def test_session_title_search_scopes_canonical_device_before_limit(tmp_path):
    store, ids = _title_catalog(
        tmp_path,
        {
            "canonical": {"machine_id": "legacy-machine"},
            "fallback": {"machine_id": "fallback-machine"},
        },
    )
    now = datetime.now(timezone.utc)
    with make_sessionmaker(store.engine)() as db:
        db.add(
            LiveSessionCatalog(
                session_id=ids["canonical"],
                provider="claude",
                environment="production",
                device_id="canonical-machine",
                started_at=now,
                last_activity_at=now,
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

    canonical = _title_matches(store, "OAuth", device_id="canonical-machine", limit=1)
    assert [hit["session_id"] for hit in canonical] == [ids["canonical"]]
    assert canonical[0]["device_id"] == "canonical-machine"
    assert _title_matches(store, "OAuth", device_id="legacy-machine") == []
    fallback = _title_matches(store, "OAuth", device_id="fallback-machine", limit=1)
    assert [hit["session_id"] for hit in fallback] == [ids["fallback"]]
    assert fallback[0]["device_id"] == "fallback-machine"


@pytest.mark.parametrize(
    "excluded",
    [
        {"owner_id": "2"},
        {"user_hidden_from_timeline": 1},
        {"environment": "test"},
        {"environment": "automation", "launch_actor": "automation", "launch_surface": "ci"},
    ],
)
def test_session_title_search_preserves_owner_and_visibility_boundaries(tmp_path, excluded):
    store, ids = _title_catalog(tmp_path, {"visible": {}, "excluded": excluded})
    assert [hit["session_id"] for hit in _title_matches(store)] == [ids["visible"]]


def test_session_title_search_covers_all_history_but_honors_explicit_scope(tmp_path):
    old = datetime.now(timezone.utc) - timedelta(days=4_000)
    store, ids = _title_catalog(
        tmp_path,
        {
            "old": {"started_at": old, "last_activity_at": old},
            "recent": {"project": "another-project", "provider": "codex"},
        },
    )
    assert {hit["session_id"] for hit in _title_matches(store)} == set(ids.values())
    assert [hit["session_id"] for hit in _title_matches(store, days_back=1)] == [ids["recent"]]
    assert [hit["session_id"] for hit in _title_matches(store, project="longhouse", provider="claude")] == [ids["old"]]
    assert _title_matches(store, provider="omp") == []


def test_session_title_search_treats_sql_wildcards_as_literal_tokens_and_bounds_the_page(tmp_path):
    store, ids = _title_catalog(
        tmp_path,
        {
            "literal": {"anchor_title": "Fix oauth_token renewal"},
            "other": {"anchor_title": "Fix oauthXtoken renewal"},
        },
    )
    assert [hit["session_id"] for hit in _title_matches(store, "oauth_token")] == [ids["literal"]]
    assert _title_matches(store, "%") == []
    hits = _title_matches(store, "renewal", limit=1)
    assert [hit["session_id"] for hit in hits] == [min(ids.values())]


@pytest.mark.asyncio
async def test_title_and_transcript_overlap_keeps_source_navigation(tmp_path, monkeypatch):
    import tempfile
    from pathlib import Path
    from uuid import UUID

    from sqlalchemy import insert

    from zerg.catalogd.client import CatalogClient
    from zerg.catalogd.server import CatalogDaemon
    from zerg.models.live_store import LiveUser
    from zerg.searchd.server import SearchDaemon
    from zerg.searchd.store import object_set_hash
    from zerg.storage_v2.render_objects import RenderObjectSpec
    from zerg.storage_v2.render_objects import RenderRecord
    from zerg.storage_v2.render_objects import seal_render_object

    store, ids = _title_catalog(tmp_path, {"oauth": {}})
    session_id = ids["oauth"]
    with store.engine.begin() as connection:
        connection.execute(insert(LiveUser.__table__), {"id": 1, "email": "owner@overlap.test", "is_active": True})
    objects = tmp_path / "objects"
    monkeypatch.setenv("LONGHOUSE_STORAGE_V2_ROOT", str(objects))
    generation, epoch = uuid4(), uuid4()
    event_id = str(uuid4())
    text = "OAuth refresh coordination was fixed in the credential broker."
    order_us = int(datetime.now(timezone.utc).timestamp() * 1_000_000)
    sealed = seal_render_object(
        objects,
        RenderObjectSpec(
            session_id=UUID(session_id),
            render_generation=generation,
            parser_revision="test",
            ordering_revision="test",
            machine_id="test-machine",
            provider="claude",
            opaque_source_id="overlap-source",
            source_epoch=epoch,
            source_envelope_id="a" * 64,
            records=(
                RenderRecord(
                    event_id=event_id,
                    order_time_us=order_us,
                    source_position=0,
                    event_subordinal=0,
                    role="assistant",
                    content_text=text,
                    raw_record_ordinal=0,
                ),
            ),
        ),
    )
    Path("/tmp/agents").mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="lh-overlap-", dir="/tmp/agents") as socket_root:
        catalog = CatalogDaemon(database_path=Path(store.engine.url.database), socket_path=Path(socket_root) / "c")
        search = SearchDaemon(database_path=tmp_path / "search.db", socket_path=Path(socket_root) / "s")
        try:
            await catalog.start()
            await search.start()
            catalog_client = CatalogClient(Path(socket_root) / "c")
            search_client = CatalogClient(Path(socket_root) / "s")
            monkeypatch.setattr(agents_search, "get_catalogd_client", lambda: catalog_client)
            monkeypatch.setattr(agents_search, "get_searchd_client", lambda: search_client)
            await search_client.call(
                "search.index.object.v2",
                {
                    "session_id": session_id,
                    "generation_id": str(generation),
                    "object_id": sealed.object_id,
                    "desired_revision": "1",
                    "provider": "claude",
                    "machine_id": "test-machine",
                    "project": "longhouse",
                    "environment": "production",
                    "cwd": None,
                    "git_repo": None,
                    "opaque_source_id": "overlap-source",
                    "source_epoch": str(epoch),
                    "records": [
                        {
                            "event_id": event_id,
                            "record_ordinal": 0,
                            "order_time_us": order_us,
                            "source_position": 0,
                            "event_subordinal": 0,
                            "role": "assistant",
                            "interaction_kind": "durable_assistant_message",
                            "content_text": text,
                            "tool_name": None,
                            "tool_output_text": None,
                            "tool_call_id": None,
                            "thread_id": None,
                            "branch_kind": "root",
                        }
                    ],
                },
            )
            await search_client.call(
                "search.index.publish.v2",
                {
                    "session_id": session_id,
                    "generation_id": str(generation),
                    "owner_id": "1",
                    "desired_revision": "1",
                    "event_count": 1,
                    "object_count": 1,
                    "object_set_hash": object_set_hash([sealed.object_id]),
                    "project": "longhouse",
                    "provider": "claude",
                    "environment": "production",
                    "cwd": None,
                    "git_repo": None,
                    "started_at": datetime.now(timezone.utc).isoformat(),
                    "hidden_from_default_timeline": False,
                    "origin_kind": None,
                },
            )
            rows = await agents_search.search_storage_v2_rows(
                owner_id=1,
                query="OAuth",
                project=None,
                provider=None,
                environment=None,
                days_back=None,
                limit=20,
                include_titles=True,
            )
            assert [row["session_id"] for row in rows] == [session_id]
            assert rows[0]["generation_id"] == str(generation)
            assert rows[0]["source_object_id"] == sealed.object_id
            assert rows[0]["search_event_id"] is not None
            assert "credential broker" in rows[0]["content_snippet"]
        finally:
            await search.close()
            await catalog.close()
            store.engine.dispose()


def _storage_row(session_id: str, *, now: datetime, machine_id: str = "cinder", launch_surface: str = "terminal"):
    return StorageSession(
        session_id=session_id,
        tenant_id="default",
        owner_id="42",
        provider="codex",
        environment="local",
        machine_id=machine_id,
        project="longhouse",
        started_at=now,
        last_activity_at=now,
        first_user_message_preview="Fix the timeline",
        user_messages=1,
        assistant_messages=1,
        raw_state="durable",
        render_state="ready",
        media_state="complete",
        origin_kind="console" if launch_surface == "test" else None,
        hidden_from_default_timeline=0,
        launch_actor="user" if launch_surface == "test" else "human_shell",
        launch_surface=launch_surface,
        commit_seq=1,
        created_at=now,
        updated_at=now,
    )


def test_timeline_session_ids_read_applies_the_same_admission(tmp_path):
    """A targeted read answers 'does this session belong here' with the page's own rules."""

    engine = make_live_engine(f"sqlite:///{tmp_path / 'targeted.db'}")
    initialize_catalog_schema(engine)
    LiveSession = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    first, second, proof = str(uuid4()), str(uuid4()), str(uuid4())
    with LiveSession() as db:
        db.add(_storage_row(first, now=now))
        db.add(_storage_row(second, now=now))
        db.add(_storage_row(proof, now=now, machine_id="provider-factory-resume", launch_surface="test"))
        db.commit()

    params = _params()
    targeted = CatalogStore(engine).list_session_timeline(
        project=params.project,
        provider=params.provider,
        environment=params.environment,
        include_test=params.include_test,
        hide_autonomous=params.hide_autonomous,
        include_automation=params.include_automation,
        device_id=params.device_id,
        days_back=params.days_back,
        limit=1,
        offset=5,
        session_ids=[proof, second],
    )

    assert [row["facts"]["catalog"]["session_id"] for row in targeted["rows"]] == [second]
    assert targeted["total"] == 1


def _stream_fakes(monkeypatch, *, messages, epoch="epoch-1", latest_seq=0, gap=None):
    class Request:
        async def is_disconnected(self):
            return not messages

    class Subscription:
        def __enter__(self):
            return self

        def __exit__(self, *_args):
            return None

        def take_overflow(self):
            return False

        async def next_message(self, *, timeout):
            return messages.pop(0) if messages else None

        def drain_nowait_messages(self):
            return []

    subscribed: list[int | None] = []

    class Bus:
        stream_epoch = epoch

        def peek_latest_seq(self, _topic):
            return latest_seq

        def replay_gap(self, _topic, *, since_seq, stream_epoch):
            return gap

        def subscribe(self, _topic, *, since_seq):
            subscribed.append(since_seq)
            return Subscription()

    runtime = SimpleNamespace(runtime_epoch="runtime-test", admission="open", host_lifecycle=lambda: {"state": "serving"})
    monkeypatch.setattr(runtime_admission_module, "runtime_admission", lambda: runtime)
    monkeypatch.setattr(live_catalog_timeline, "get_pubsub", lambda: Bus())
    return Request(), subscribed


def _card(session_id: str, state: str):
    head = SimpleNamespace(id=session_id)
    return SimpleNamespace(
        thread_id=session_id,
        head=head,
        model_dump=lambda mode: {"thread_id": session_id, "head": {"id": session_id, "session_state": {"state": state}}},
    )


def test_live_catalog_timeline_reads_only_the_woken_session(monkeypatch):
    open_id, closed_id = str(uuid4()), str(uuid4())
    messages = [SimpleNamespace(seq=7, payload={"session_id": open_id}), SimpleNamespace(seq=8, payload={"session_id": closed_id})]
    request, _subscribed = _stream_fakes(monkeypatch, messages=messages)
    reads: list[list[str] | None] = []

    def list_snapshot(*, params, owner_id, session_ids=None):
        reads.append(session_ids)
        if session_ids is None:
            if len(reads) == 1:
                return SimpleNamespace(sessions=[_card(open_id, "idle"), _card(closed_id, "idle")], total=2, has_real_sessions=True)
            return SimpleNamespace(sessions=[_card(open_id, "thinking")], total=1, has_real_sessions=True)
        # The first session started working; the second left the page.
        return SimpleNamespace(sessions=[_card(open_id, "thinking")] if open_id in session_ids else [], total=1, has_real_sessions=True)

    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_timeline(request, params=_params(), skip_initial_replay=True, owner_id=1)
        return [event async for event in stream]

    events = asyncio.run(collect())
    changes = [(event["event"], event.get("id")) for event in events if event["event"].startswith("session_")]

    # A change inside the list is one targeted read; a session leaving it is
    # answered by a page read, so the remove carries the page total.
    assert reads == [None, [open_id], [closed_id], None]
    assert changes == [("session_upsert", "epoch-1:7"), ("session_remove", "epoch-1:8")]
    upsert = json.loads(next(event for event in events if event["event"] == "session_upsert")["data"])
    assert upsert["session"]["head"]["session_state"]["state"] == "thinking"
    # A targeted read does not know the page total, so it does not claim one.
    assert "total" not in upsert
    remove = json.loads(next(event for event in events if event["event"] == "session_remove")["data"])
    assert remove["total"] == 1


def test_live_catalog_timeline_sends_the_page_total_when_a_session_joins_the_list(monkeypatch):
    """A new session (a Console session's first turn) arrives with the real total.

    The targeted read counts only the sessions it read, so an upsert built from
    it has no total, and the web list kept its old one: "Showing 5 of 4
    sessions" (2026-12-09). The stream answers a session joining the list with
    a page read instead.
    """

    old_ids = [str(uuid4()) for _ in range(4)]
    new_id = str(uuid4())
    messages = [SimpleNamespace(seq=9, payload={"session_id": new_id})]
    request, _subscribed = _stream_fakes(monkeypatch, messages=messages)
    reads: list[list[str] | None] = []

    def list_snapshot(*, params, owner_id, session_ids=None):
        reads.append(session_ids)
        if session_ids is not None:
            return SimpleNamespace(
                sessions=[_card(sid, "thinking") for sid in session_ids if sid == new_id], total=1, has_real_sessions=True
            )
        ids = old_ids if len(reads) == 1 else [new_id, *old_ids]
        return SimpleNamespace(
            sessions=[_card(sid, "thinking" if sid == new_id else "idle") for sid in ids], total=len(ids), has_real_sessions=True
        )

    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", list_snapshot)

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_timeline(request, params=_params(), skip_initial_replay=True, owner_id=1)
        return [event async for event in stream]

    events = asyncio.run(collect())
    upserts = [json.loads(event["data"]) for event in events if event["event"] == "session_upsert"]

    assert reads == [None, [new_id], None]
    assert [frame["session"]["thread_id"] for frame in upserts] == [new_id]
    assert upserts[0]["total"] == 5


def test_live_catalog_timeline_resumes_from_last_event_id(monkeypatch):
    request, subscribed = _stream_fakes(monkeypatch, messages=[], latest_seq=40)
    reads = []
    monkeypatch.setattr(
        live_catalog_timeline,
        "list_live_catalog_timeline",
        lambda **kwargs: reads.append(kwargs) or SimpleNamespace(sessions=[], total=0, has_real_sessions=False),
    )

    async def collect(last_event_id):
        stream = live_catalog_timeline.stream_live_catalog_timeline(
            request, params=_params(), skip_initial_replay=True, owner_id=1, last_event_id=last_event_id
        )
        return [event async for event in stream]

    asyncio.run(collect("epoch-1:33"))
    # Same process and the wakes are still buffered: replay them, no page read.
    assert subscribed == [33]
    assert reads == []


def test_live_catalog_timeline_reconnect_across_restart_replays_the_page(monkeypatch):
    session_id = str(uuid4())
    request, subscribed = _stream_fakes(monkeypatch, messages=[], latest_seq=40, epoch="epoch-2")
    monkeypatch.setattr(
        live_catalog_timeline,
        "list_live_catalog_timeline",
        lambda **_kwargs: SimpleNamespace(sessions=[_card(session_id, "idle")], total=1, has_real_sessions=True),
    )

    async def collect():
        stream = live_catalog_timeline.stream_live_catalog_timeline(
            request, params=_params(), skip_initial_replay=True, owner_id=1, last_event_id="epoch-1:33"
        )
        return [event async for event in stream]

    events = asyncio.run(collect())
    # The cursor belongs to another process: start fresh and send the page even
    # though the original URL asked to skip it.
    assert subscribed == [40]
    assert [event["event"] for event in events if event["event"].startswith("session_")] == ["session_upsert"]


@pytest.mark.asyncio
async def test_lexical_session_search_ranks_strong_bm25_and_title_matches_first(monkeypatch):
    # bm25() is negative and more negative is stronger. Searchd returns rows in
    # that order; the lexical lane must not invert it when it scores them.
    weak, strong, titled, title_only = (str(uuid4()) for _ in range(4))

    class _Searchd:
        async def call(self, method, params, *, timeout_seconds=None):
            assert method == "search.query.v2"
            return {
                "results": [
                    {"session_id": titled, "content_snippet": "titled hit", "rank": -27.0},
                    {"session_id": strong, "content_snippet": "strong hit", "rank": -20.0},
                    {"session_id": weak, "content_snippet": "weak hit", "rank": -0.5},
                ]
            }

    async def titles(**_kwargs):
        return [
            {"session_id": weak, "content_snippet": "Weak title", "rank": 0.0, "title_match": True},
            {"session_id": title_only, "content_snippet": "Title only", "rank": 0.0, "title_match": True},
            {"session_id": titled, "content_snippet": "Titled", "rank": 0.0, "title_match": True},
        ]

    monkeypatch.setattr(agents_search, "get_searchd_client", lambda: _Searchd())
    monkeypatch.setattr(agents_search, "_session_title_search", titles)

    matches, lanes = await agents_search.search_session_matches(
        owner_id=7,
        query="nomad",
        project=None,
        provider=None,
        environment=None,
        days_back=None,
        include_test=False,
        include_automation=False,
        mode="lexical",
        limit=10,
        timeout_seconds=5.0,
        degraded=[],
    )

    assert lanes == ["lexical"]
    assert [match.session_id for match in matches] == [titled, weak, title_only, strong]
    assert matches[0].evidence == "titled hit"
