"""Semantic storage convergence runs from the durable projector ledger."""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from uuid import uuid4

import pytest

import zerg.services.semantic_v2_projector as semantic_projector


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("render_state", "changed", "wakes_clients"),
    [
        ("ready", {"resealed": 0, "rows_changed": 1}, True),
        ("ready", {"resealed": 1, "rows_changed": 0}, True),
        # The usual pass after a Claude commit only marks new objects settled.
        ("ready", {"resealed": 0, "rows_changed": 0}, False),
        ("retired", {"resealed": 1, "rows_changed": 1}, False),
    ],
)
async def test_claude_semantic_repair_runs_from_claim_and_completes(monkeypatch, render_state, changed, wakes_clients):
    # A retired session (its generations superseded on purpose) completes
    # without a repair instead of failing on its missing current generation.
    session_id = str(uuid4())
    generation_id = str(uuid4())
    calls: list[tuple[str, dict]] = []

    class Catalog:
        async def call(self, method, params=None, **_kwargs):
            params = params or {}
            calls.append((method, params))
            if method == "projector.state.claim.v2":
                return {
                    "claimed": [
                        {
                            "session_id": session_id,
                            "claimed_revision": "12",
                            "failure_count": 0,
                        }
                    ]
                }
            if method == "storage.session.projector.read.v2":
                return {
                    "found": True,
                    "session": {
                        "session_id": session_id,
                        "provider": "claude",
                        "owner_id": "42",
                        "semantic_projection_version": 0,
                        "current_render_generation": generation_id,
                        "render_state": render_state,
                    },
                }
            if method == "projector.state.complete.v2":
                return {"changed": True}
            raise AssertionError(f"unexpected catalog call: {method}")

    repairs: list[dict] = []

    async def repair(**kwargs):
        repairs.append(kwargs)
        kwargs["changed"].update(changed)
        return {"complete": True, "rows_changed": any(changed.values())}

    monkeypatch.setattr(semantic_projector, "repair_storage_session_semantic_projection", repair)
    import zerg.services.session_pubsub as session_pubsub

    wakes: list[dict] = []
    monkeypatch.setattr(session_pubsub, "publish_session_transcript_rewrite", lambda **kwargs: wakes.append(kwargs))
    catalog = Catalog()
    projector = semantic_projector.SemanticV2Projector(
        catalog=catalog,
        render_workers=object(),
        raw_workers=object(),
        worker_id="semantic-v2:test",
    )

    claimed = await projector.run_once(limit=1, now=datetime(2026, 8, 20, tzinfo=UTC))

    assert claimed == 1
    if render_state == "retired":
        assert repairs == []
    else:
        assert len(repairs) == 1
        assert repairs[0]["session_id"] == session_id
        assert repairs[0]["generation_id"] == generation_id
    assert [method for method, _params in calls] == [
        "projector.state.claim.v2",
        "storage.session.projector.read.v2",
        "projector.state.complete.v2",
    ]
    assert calls[-1][1]["completed_revision"] == 12
    # A repair that changed served rows raised the transcript revision (a
    # resealed object does even with no corrected row): the session's page and
    # every list are woken, or they keep the old revision. One that changed
    # none left the revision alone, and a wake would only make pages read.
    if wakes_clients:
        assert wakes == [{"session_id": session_id, "provider": "claude", "source": "semantic_projection"}]
    else:
        assert wakes == []


@pytest.mark.asyncio
async def test_a_repair_that_fails_after_resealing_still_wakes_clients(monkeypatch):
    # Dogfood 2026-12-11: "raw manifest changed during semantic repair" after
    # objects were resealed. The revision had moved and nothing said so.
    session_id = str(uuid4())

    class Catalog:
        async def call(self, method, params=None, **_kwargs):
            if method == "projector.state.claim.v2":
                return {"claimed": [{"session_id": session_id, "claimed_revision": "3", "failure_count": 0}]}
            if method == "storage.session.projector.read.v2":
                return {
                    "found": True,
                    "session": {
                        "session_id": session_id,
                        "provider": "claude",
                        "owner_id": "42",
                        "semantic_projection_version": 0,
                        "current_render_generation": str(uuid4()),
                        "render_state": "ready",
                    },
                }
            if method == "projector.state.fail.v2":
                return {"changed": True}
            raise AssertionError(f"unexpected catalog call: {method}")

    async def repair(**kwargs):
        kwargs["changed"]["resealed"] = 1
        raise semantic_projector.StorageV2SemanticRecoveryPermanentError("raw manifest changed during semantic repair")

    monkeypatch.setattr(semantic_projector, "repair_storage_session_semantic_projection", repair)
    import zerg.services.session_pubsub as session_pubsub

    wakes: list[dict] = []
    monkeypatch.setattr(session_pubsub, "publish_session_transcript_rewrite", lambda **kwargs: wakes.append(kwargs))
    projector = semantic_projector.SemanticV2Projector(
        catalog=Catalog(), render_workers=object(), raw_workers=object(), worker_id="semantic-v2:test"
    )

    assert await projector.run_once(limit=1, now=datetime(2026, 12, 11, tzinfo=UTC)) == 1
    assert wakes == [{"session_id": session_id, "provider": "claude", "source": "semantic_projection"}]
