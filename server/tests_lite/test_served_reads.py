"""The deploy probe reads what a page reads, against a real catalog.

GET /api/health/served runs the timeline, detail and transcript reads as the
owner of the newest session. These tests run it through the real route against
a real catalogd, and pin that a failing served read fails the probe.
"""

from __future__ import annotations

import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta

import pytest
from cryptography.fernet import Fernet

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

from tests_lite.live_catalog_harness import live_catalog  # noqa: E402, F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: E402, F401


@pytest.fixture
def probe(live_catalog_client, monkeypatch):
    from zerg.routers import health

    def call():
        health._served_health_cache = None
        return live_catalog_client.get("/health/served")

    yield call
    health._served_health_cache = None


def test_the_catalog_names_the_newest_owned_session(live_catalog):
    owner_id = live_catalog.create_user("owner@probe.test")
    now = datetime.now(UTC).replace(microsecond=0)
    live_catalog.commit_session(owner_id=owner_id, texts=("older",), now=now - timedelta(days=1))
    newest = live_catalog.commit_session(owner_id=owner_id, texts=("newest",), now=now - timedelta(minutes=5))

    snapshot = live_catalog.rpc("deployment.read_consistency.v2", {"observed_at": now.isoformat()})

    assert snapshot["probe_session"] == {"session_id": str(newest.session_id), "owner_id": str(owner_id)}


def test_the_probe_passes_only_after_reading_the_timeline_detail_and_transcript(live_catalog, probe, monkeypatch):
    from zerg.services import live_catalog_timeline

    owner_id = live_catalog.create_user("owner@probe.test")
    seeded = live_catalog.commit_session(owner_id=owner_id, texts=("first line", "second line"))
    opened = []
    real_detail = live_catalog_timeline.read_live_catalog_session

    def spy(session_id, **kwargs):
        opened.append(session_id)
        return real_detail(session_id, **kwargs)

    monkeypatch.setattr(live_catalog_timeline, "read_live_catalog_session", spy)

    response = probe()

    assert response.status_code == 200, response.json()
    assert response.json()["status"] == "pass"
    assert opened == [seeded.session_id]


def test_the_probe_opens_the_session_the_timeline_shows_not_the_newest_stored_one(live_catalog, probe, monkeypatch):
    """On hosted-qa-a the newest stored session was one the detail read does not serve,
    and the probe failed every deploy on it. It opens the first card the timeline shows."""
    from zerg.services import live_catalog_timeline

    owner_id = live_catalog.create_user("owner@probe.test")
    now = datetime.now(UTC).replace(microsecond=0)
    visible = live_catalog.commit_session(owner_id=owner_id, texts=("visible",), now=now - timedelta(hours=1))
    live_catalog.commit_session(
        owner_id=owner_id,
        texts=("a test run",),
        now=now - timedelta(minutes=1),
        session_facts_overrides={"environment": "test"},
    )
    opened = []
    real_detail = live_catalog_timeline.read_live_catalog_session

    def spy(session_id, **kwargs):
        opened.append(session_id)
        return real_detail(session_id, **kwargs)

    monkeypatch.setattr(live_catalog_timeline, "read_live_catalog_session", spy)

    response = probe()

    assert response.status_code == 200, response.json()
    assert opened == [visible.session_id]


def test_a_tenant_with_no_session_yet_still_passes_on_the_catalog_check(live_catalog, probe):
    response = probe()

    assert response.status_code == 200, response.json()
    assert response.json()["status"] == "pass"


def test_a_served_read_that_raises_fails_the_probe(live_catalog, probe, monkeypatch):
    from zerg.services import live_catalog_timeline

    owner_id = live_catalog.create_user("owner@probe.test")
    live_catalog.commit_session(owner_id=owner_id)

    def broken(*_args, **_kwargs):
        raise RuntimeError("no such column: live_session_catalog.renamed_column")

    monkeypatch.setattr(live_catalog_timeline, "list_live_catalog_timeline", broken)

    response = probe()

    body = response.json()
    assert response.status_code == 503, body
    assert body["status"] == "fail"
    assert body["error"] == "RuntimeError"
