"""`search_sessions`: the one session search behind every typed-query listing."""

from __future__ import annotations

import os

import pytest
from fastapi import HTTPException

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite._session_search_fakes import install_session_search
from tests_lite._session_search_fakes import make_match
from tests_lite._session_search_fakes import make_session
from tests_lite._session_search_fakes import new_ids
from tests_lite._session_search_fakes import run_search
from zerg.services.catalog_read_gateway import CatalogReadError

_DEAD = HTTPException(status_code=503, detail={"code": "search_unavailable", "message": "The derived search index is unavailable."})


@pytest.mark.asyncio
async def test_both_lanes_run_and_agreement_outranks_solo_hits(monkeypatch):
    lexical_only, shared, dense_only = new_ids(3)
    calls = install_session_search(
        monkeypatch,
        lexical=[make_match(lexical_only, evidence="lex"), make_match(shared, evidence="lex")],
        dense=[make_match(shared, evidence="dense"), make_match(dense_only, evidence="dense")],
    )

    page = await run_search(limit=2)

    assert page.lanes == ["lexical", "dense"]
    assert page.degraded == []
    assert [session.id for session in page.sessions] == [shared, lexical_only]
    # Each lane overfetches so fusion and the visibility filters have candidates to spare.
    assert calls.lexical[0]["candidate_depth"] == calls.dense[0]["max_results"] == 10


@pytest.mark.asyncio
async def test_every_fused_id_survives_when_the_limit_allows(monkeypatch):
    lexical_only, shared, dense_only = new_ids(3)
    install_session_search(
        monkeypatch,
        lexical=[make_match(lexical_only), make_match(shared)],
        dense=[make_match(shared), make_match(dense_only)],
    )

    page = await run_search()

    assert [session.id for session in page.sessions] == [shared, lexical_only, dense_only]


@pytest.mark.asyncio
async def test_a_dead_lane_is_reported_and_the_other_still_answers(monkeypatch):
    session_id = new_ids(1)[0]
    install_session_search(monkeypatch, lexical=[make_match(session_id)], dense=_DEAD)

    page = await run_search()

    assert page.lanes == ["lexical"]
    assert [failure.lane for failure in page.degraded] == ["dense"]
    assert page.degraded[0].code == "search_unavailable"
    assert [session.id for session in page.sessions] == [session_id]


@pytest.mark.asyncio
async def test_both_lanes_down_raises_the_lexical_fault(monkeypatch):
    install_session_search(monkeypatch, lexical=_DEAD, dense=HTTPException(status_code=503, detail={"code": "other"}))

    with pytest.raises(HTTPException) as raised:
        await run_search()

    assert raised.value is _DEAD


@pytest.mark.asyncio
async def test_a_non_lane_fault_is_not_swallowed(monkeypatch):
    install_session_search(monkeypatch, lexical=[], dense=RuntimeError("bug"))

    with pytest.raises(RuntimeError):
        await run_search()


@pytest.mark.asyncio
async def test_visibility_filters_drop_hidden_test_automation_and_autonomous_sessions(monkeypatch):
    hidden, test_env, e2e_env, automation, autonomous, other_device, visible = new_ids(7)
    sessions = {
        hidden: make_session(hidden, user_hidden_from_timeline=True),
        test_env: make_session(test_env, environment="test"),
        e2e_env: make_session(e2e_env, environment="e2e"),
        automation: make_session(automation, environment="automation"),
        autonomous: make_session(autonomous, user_messages=0),
        other_device: make_session(other_device, device_id="laptop"),
        visible: make_session(visible, device_id="desk"),
    }
    everyone = [hidden, test_env, e2e_env, automation, autonomous, other_device, visible]
    install_session_search(monkeypatch, lexical=[make_match(item) for item in everyone], sessions=sessions)

    default = await run_search(device_id="desk")
    assert [session.id for session in default.sessions] == [visible]

    inclusive = await run_search(include_test=True, include_automation=True, hide_autonomous=False)
    assert [session.id for session in inclusive.sessions] == [test_env, e2e_env, automation, autonomous, other_device, visible]


@pytest.mark.asyncio
async def test_hydration_is_batched_owner_scoped_and_stops_at_the_limit(monkeypatch):
    ids = new_ids(100)
    calls = install_session_search(monkeypatch, lexical=[make_match(item) for item in ids])

    page = await run_search(owner_id=7, limit=21)

    assert [len(batch) for batch in calls.batches] == [20, 20]
    assert set(calls.owners) == {7}
    assert [session.id for session in page.sessions] == ids[:21]


@pytest.mark.asyncio
async def test_a_session_the_catalog_cannot_project_costs_only_its_own_row(monkeypatch):
    gone, kept = new_ids(2)
    install_session_search(monkeypatch, lexical=[make_match(gone), make_match(kept)], sessions={gone: None})

    page = await run_search()

    assert [session.id for session in page.sessions] == [kept]


@pytest.mark.asyncio
async def test_a_catalog_error_propagates_instead_of_returning_raw_index_rows(monkeypatch):
    install_session_search(monkeypatch, lexical=[make_match(new_ids(1)[0])])

    def read_sessions(_requested, *, owner_id):
        raise CatalogReadError("catalog_unavailable", "catalog deadline")

    monkeypatch.setattr("zerg.routers.agents_search.read_live_catalog_sessions", read_sessions)

    with pytest.raises(CatalogReadError):
        await run_search()


@pytest.mark.asyncio
async def test_the_matched_event_role_snippet_and_score_ride_onto_the_session(monkeypatch):
    session_id = new_ids(1)[0]
    install_session_search(
        monkeypatch,
        lexical=[make_match(session_id, score=0.5, evidence="joined marker", role="assistant", event_id=9)],
    )

    session = (await run_search()).sessions[0]

    assert (session.match_snippet, session.match_role, session.match_event_id) == ("joined marker", "assistant", "9")
    assert session.match_score is not None


@pytest.mark.asyncio
async def test_absent_days_back_reaches_both_lanes_unbounded(monkeypatch):
    calls = install_session_search(monkeypatch)

    await run_search(days_back=None)

    assert calls.lexical[0]["since_days"] is None
    assert calls.dense[0]["since_days"] is None
