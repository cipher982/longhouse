"""`/agents/sessions/{id}/events` reads one transcript page, not a workspace.

The external poller pages a session from the start, 200 events per page, with
cursors, every few minutes. On the dogfood host its sessions hold small
objects (about 1.5 events each), so one page reads about 140 objects. These
tests pin what such a page costs in catalog RPCs and worker round trips, and
that the route serves exactly the workspace's projection of the same page.
"""

from __future__ import annotations

import collections
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite.live_catalog_harness import live_catalog  # noqa: F401,E402
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: F401,E402
from zerg.catalogd.client import CatalogClient  # noqa: E402
from zerg.services import catalog_read_gateway  # noqa: E402
from zerg.services import render_object_workers  # noqa: E402
from zerg.services.session_views import SessionProjectionResponse  # noqa: E402
from zerg.services.storage_v2_workspace import build_storage_v2_workspace  # noqa: E402

# Two events per object, as a live session ships them.
_OBJECTS = 260
_PAGE = 200


def _seed(live_catalog, *, provider: str):
    owner_id = live_catalog.create_user(f"events-page-{provider}@example.test")
    token = live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")
    session_id, generation_id = uuid4(), uuid4()
    base = datetime(2026, 11, 1, tzinfo=UTC)
    for index in range(_OBJECTS):
        live_catalog.commit_session(
            owner_id=owner_id,
            session_id=session_id,
            generation_id=generation_id,
            provider=provider,
            texts=(f"question {index}", f"answer {index}"),
            now=base + timedelta(seconds=index),
        )
    return owner_id, token, session_id


@pytest.fixture()
def rpc_counts(monkeypatch):
    """Catalog RPCs and render worker round trips, by name."""

    counts: collections.Counter[str] = collections.Counter()
    call = CatalogClient.call
    sync_call = catalog_read_gateway.call_catalogd_sync
    worker_round_trip = render_object_workers.RenderObjectWorkerPool._read_with_recovery

    async def counted_call(self, method, params=None, **kwargs):
        counts[method] += 1
        return await call(self, method, params, **kwargs)

    def counted_sync_call(path, method, *args, **kwargs):
        counts[method] += 1
        return sync_call(path, method, *args, **kwargs)

    async def counted_round_trip(self, *args, **kwargs):
        counts["render_worker_round_trip"] += 1
        return await worker_round_trip(self, *args, **kwargs)

    monkeypatch.setattr(CatalogClient, "call", counted_call)
    monkeypatch.setattr(catalog_read_gateway, "call_catalogd_sync", counted_sync_call)
    monkeypatch.setattr(render_object_workers.RenderObjectWorkerPool, "_read_with_recovery", counted_round_trip)
    return counts


def _page_all(client, token, session_id, rpc_counts, **params):
    """Every page of one paging pass, with the RPCs each page cost."""

    pages, cursor = [], None
    while True:
        rpc_counts.clear()
        response = client.get(
            f"/agents/sessions/{session_id}/events",
            params={**params, **({"cursor": cursor} if cursor else {})},
            headers={"X-Agents-Token": token},
        )
        assert response.status_code == 200, response.text
        body = response.json()
        pages.append((cursor, body, dict(rpc_counts)))
        cursor = body["next_cursor"]
        if not body["has_more"]:
            return pages
        assert cursor


@pytest.mark.parametrize("provider", ["codex", "claude"])
def test_poller_pages_cost_one_read_of_each_kind(live_catalog, live_catalog_client, rpc_counts, provider):
    """A 200-event start page: one session read, one storage read, one manifest call.

    Before this change the same page cost two manifest calls (32 descriptors,
    then 96) and one worker round trip per object (101). Claude pages read
    their whole manifest window for branch inference (three manifest calls and
    260 round trips on the first page before), so they cost more, still batched.
    """

    _owner_id, token, session_id = _seed(live_catalog, provider=provider)

    pages = _page_all(live_catalog_client, token, session_id, rpc_counts, anchor="start", limit=_PAGE, branch_mode="head")

    assert [len(body["events"]) for _cursor, body, _counts in pages] == [200, 200, 120]
    events = [event["content_text"] for _cursor, body, _counts in pages for event in body["events"]]
    assert events == [text for index in range(_OBJECTS) for text in (f"question {index}", f"answer {index}")]
    for _cursor, _body, counts in pages:
        assert counts["session.shadow_state.read.v2"] == 1
        assert counts["storage.session.read.v2"] == 1
        # A Claude start page reads to the end of its manifest window (up to
        # 1000 objects) for branch inference, so its first page grows once.
        assert counts["storage.session.render_manifest.v2"] <= (1 if provider == "codex" else 2)
        # Read-ahead batches of up to 32 objects; a page needs about 101.
        assert counts["render_worker_round_trip"] <= (10 if provider == "codex" else 12)


def test_events_pages_serve_the_workspace_projection(live_catalog, live_catalog_client):
    """Byte-equal to what the workspace builds for the same page, for every anchor and mode."""

    owner_id, token, session_id = _seed(live_catalog, provider="claude")

    async def workspace_projection(kwargs):
        workspace = await build_storage_v2_workspace(session_id=session_id, owner_id=owner_id, **kwargs)
        assert workspace is not None
        return workspace["projection"]

    for params in (
        {"anchor": "start", "limit": 200, "branch_mode": "head"},
        {"anchor": "start", "limit": 37, "branch_mode": "all"},
        {"anchor": "tail", "limit": 100, "branch_mode": "head"},
    ):
        cursor = None
        for _page in range(20):
            response = live_catalog_client.get(
                f"/agents/sessions/{session_id}/projection",
                params={**params, **({"cursor": cursor} if cursor else {})},
                headers={"X-Agents-Token": token},
            )
            assert response.status_code == 200, response.text
            # The browser's workspace read of the same page, on the app's own loop.
            expected = live_catalog_client.portal.call(workspace_projection, {"cursor": cursor, **params})
            assert response.json() == SessionProjectionResponse.model_validate(expected).model_dump(mode="json")

            events = live_catalog_client.get(
                f"/agents/sessions/{session_id}/events",
                params={**params, **({"cursor": cursor} if cursor else {})},
                headers={"X-Agents-Token": token},
            )
            assert events.status_code == 200, events.text
            body = events.json()
            assert [event["id"] for event in body["events"]] == [item["event"]["id"] for item in expected["items"]]
            assert body["events"] == [event for item in response.json()["items"] for event in [item["event"]]]
            for key in ("total", "branch_mode", "abandoned_events", "generation_id", "next_cursor", "has_more"):
                assert body[key] == expected[key], key
            cursor = body["next_cursor"]
            if not body["has_more"]:
                break
        else:
            pytest.fail(f"paging did not finish: {params}")
