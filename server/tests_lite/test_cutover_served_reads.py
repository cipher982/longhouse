"""The cutover probe reads what a page reads, against a real catalog.

The deployment probe used to prove only the catalog's schema version and commit
coordinate. A schema change that broke the timeline or a session page passed it,
was reopened to users, and stayed up because the image was never rolled back.
The probe now runs the timeline, detail and transcript reads as the owner of the
newest session; these tests run it through the real route against a real
catalogd, and pin that a failing served read fails the probe.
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

from tests_lite.live_catalog_harness import DEFAULT_INTERNAL_SECRET  # noqa: E402
from tests_lite.live_catalog_harness import live_catalog  # noqa: E402, F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: E402, F401

ATTEMPT = "served-read-attempt"


@pytest.fixture
def probe(live_catalog_client, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_PENDING", "1")
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_GENERATION", "7")
    from zerg import build_info
    from zerg.routers import internal_deployments
    from zerg.services.runtime_admission import RuntimeAdmission

    runtime = RuntimeAdmission()
    runtime.observe_candidate(attempt_id=ATTEMPT, generation="7")
    # The gate is consistency of a ready candidate, so readiness comes first.
    runtime.mark_candidate_ready(attempt_id=ATTEMPT)
    monkeypatch.setattr(internal_deployments, "runtime_admission", lambda: runtime)
    monkeypatch.setattr(
        build_info,
        "load",
        lambda: build_info.BuildIdentity("1.0.0", "a" * 40, "a" * 8, False, "2026-12-04T00:00:00Z", "dev"),
    )

    def call():
        return live_catalog_client.get(
            f"/internal/deployments/{ATTEMPT}/read-consistency",
            params={"runtime_epoch": runtime.runtime_epoch},
            headers={"X-Internal-Token": DEFAULT_INTERNAL_SECRET},
        )

    return call


def test_the_catalog_names_the_newest_owned_session(live_catalog):
    owner_id = live_catalog.create_user("owner@probe.test")
    now = datetime.now(UTC).replace(microsecond=0)
    live_catalog.commit_session(owner_id=owner_id, texts=("older",), now=now - timedelta(days=1))
    newest = live_catalog.commit_session(owner_id=owner_id, texts=("newest",), now=now - timedelta(minutes=5))

    snapshot = live_catalog.rpc("deployment.read_consistency.v2", {"observed_at": now.isoformat()})

    assert snapshot["probe_session"] == {"session_id": str(newest.session_id), "owner_id": str(owner_id)}


def test_the_probe_passes_only_after_reading_the_timeline_detail_and_transcript(live_catalog, probe):
    owner_id = live_catalog.create_user("owner@probe.test")
    seeded = live_catalog.commit_session(owner_id=owner_id, texts=("first line", "second line"))

    response = probe()

    body = response.json()
    assert response.status_code == 200, body
    assert body["outcome"] == "pass"
    detail = body["detail"]
    assert detail.startswith("served reads passed in "), detail
    assert "timeline 1 cards" in detail and f"detail {seeded.session_id}" in detail, detail
    assert "transcript 0 items" not in detail, detail


def test_the_probe_opens_the_session_the_timeline_shows_not_the_newest_stored_one(live_catalog, probe):
    """On hosted-qa-a the newest stored session was one the detail read does not serve,
    and the probe failed every cutover on it. It opens the first card the timeline shows."""
    owner_id = live_catalog.create_user("owner@probe.test")
    now = datetime.now(UTC).replace(microsecond=0)
    visible = live_catalog.commit_session(owner_id=owner_id, texts=("visible",), now=now - timedelta(hours=1))
    live_catalog.commit_session(
        owner_id=owner_id,
        texts=("a test run",),
        now=now - timedelta(minutes=1),
        session_facts_overrides={"environment": "test"},
    )

    response = probe()

    body = response.json()
    assert response.status_code == 200, body
    assert f"detail {visible.session_id}" in body["detail"], body["detail"]


def test_a_tenant_with_no_session_yet_still_passes_on_the_catalog_check(live_catalog, probe):
    response = probe()

    assert response.status_code == 200, response.json()
    assert response.json()["detail"] == "served reads skipped: no owned session yet"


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
    assert body["outcome"] == "fail"
    assert "served read failed" in body["detail"] and "renamed_column" in body["detail"], body
