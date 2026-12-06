"""The browser routes behind "export my data" and "delete my account".

Runs on the live catalog harness, the production auth path: a refreshed session
is refused, the account email must be typed, only the owner reaches an export,
and the hosted workspace is only handed to the control plane after every store
was purged.
"""

from __future__ import annotations

import os
import time

import jwt

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import pytest  # noqa: E402
from tests_lite._archive_tier_fixture import make_archive_tier  # noqa: E402
from tests_lite.live_catalog_harness import LiveCatalog  # noqa: E402
from tests_lite.live_catalog_harness import live_catalog  # noqa: E402, F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: E402, F401
from zerg.auth import session_tokens  # noqa: E402

EMAIL = "owner@delete.test"


class _FakeSearch:
    async def call(self, method, params, **_kwargs):
        return {"deleted": True, "changed": False}


@pytest.fixture()
def owner(live_catalog, live_catalog_client, tmp_path, monkeypatch):  # noqa: F811
    make_archive_tier(tmp_path / "archive-tier", monkeypatch)
    monkeypatch.setenv("LONGHOUSE_EXPORT_ROOT", str(tmp_path / "exports"))
    monkeypatch.setattr("zerg.services.data_deletion.get_searchd_client", lambda: _FakeSearch())
    monkeypatch.delenv("INSTANCE_ID", raising=False)
    user_id = live_catalog.create_user(EMAIL)
    return user_id


def _cookie(live, owner_id, *, login=True, email=EMAIL):
    return {"longhouse_session": live.browser_cookie(owner_id=owner_id, email=email, login=login)}


def _stale(live, owner_id):
    token = live.browser_cookie(owner_id=owner_id, email=EMAIL, login=True)
    payload = jwt.decode(token, options={"verify_signature": False})
    payload["auth_time"] = int(time.time()) - 3600
    return {"longhouse_session": session_tokens._encode_jwt(payload, session_tokens.JWT_SECRET)}


def _delete_account(client, cookies, **body):
    return client.request("DELETE", "/user-data/account", json={"confirm": True, **body}, cookies=cookies)


def test_account_deletion_needs_a_recent_sign_in(live_catalog, live_catalog_client, owner):  # noqa: F811
    for cookies in (_cookie(live_catalog, owner, login=False), _stale(live_catalog, owner)):
        response = _delete_account(live_catalog_client, cookies, confirmation=EMAIL)
        assert response.status_code == 403, response.text
        assert response.json()["detail"]["code"] == "reauth_required"


def test_account_deletion_needs_the_email_typed_exactly(live_catalog, live_catalog_client, owner):  # noqa: F811
    cookies = _cookie(live_catalog, owner)
    for typed in ("", "delete my account", "someone@else.test"):
        response = _delete_account(live_catalog_client, cookies, confirmation=typed)
        assert response.status_code == 400, response.text
    assert _delete_account(live_catalog_client, cookies, confirmation=EMAIL, confirm=False).status_code == 400


def test_self_hosted_account_deletion_reports_every_tier_and_no_workspace_to_remove(live_catalog, live_catalog_client, owner):  # noqa: F811
    live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    response = _delete_account(live_catalog_client, _cookie(live_catalog, owner), confirmation=EMAIL.upper())

    assert response.status_code == 200, response.text
    body = response.json()
    assert body["complete"] is True and body["partial"] == []
    assert body["workspace_removal"] == "not_applicable"
    # Machines are cut off so none can ship the transcripts back.
    assert body["device_tokens_revoked"] == 1
    listed = live_catalog.rpc("auth.device.list.v2", {"owner_id": owner, "include_revoked": False})["tokens"]
    assert listed == []
    tiers = {tier["name"]: tier["state"] for tier in body["tiers"]}
    assert set(tiers) == {"live_catalog", "search_index", "object_store", "media_objects", "archive_database", "archive_files", "backups"}
    assert tiers["backups"] == "ages_out"
    assert "two years" in next(t["detail"] for t in body["tiers"] if t["name"] == "backups")


def test_hosted_workspace_is_removed_through_the_control_plane_after_the_purge(live_catalog, live_catalog_client, owner, monkeypatch):  # noqa: F811
    calls = []

    class _Response:
        status_code = 200
        text = "{}"

    class _Client:
        def __init__(self, **_kwargs):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *_exc):
            return False

        async def post(self, url, headers=None):
            calls.append((url, headers))
            return _Response()

    monkeypatch.setenv("INSTANCE_ID", "qa-tenant")
    monkeypatch.setattr(
        "zerg.services.account_closure.get_settings",
        lambda: type("S", (), {"control_plane_url": "https://cp.test", "internal_api_secret": "s" * 32})(),
    )
    monkeypatch.setattr("zerg.services.account_closure.httpx.AsyncClient", _Client)

    response = _delete_account(live_catalog_client, _cookie(live_catalog, owner), confirmation=EMAIL)

    assert response.status_code == 200, response.text
    assert response.json()["workspace_removal"] == "requested"
    assert calls == [("https://cp.test/api/tenant/qa-tenant/close-account", {"X-Internal-Token": "s" * 32})]


def test_hosted_workspace_is_not_removed_when_a_store_still_holds_data(live_catalog, live_catalog_client, owner, monkeypatch):  # noqa: F811
    from zerg.services.archive_purge import ArchivePurgeResult

    monkeypatch.setattr(
        "zerg.services.data_deletion.purge_archive_sessions",
        lambda *_a, **_k: ArchivePurgeResult(errors=["archive database purge failed: disk went away"]),
    )
    monkeypatch.setenv("INSTANCE_ID", "qa-tenant")

    async def must_not_run():
        raise AssertionError("workspace removal requested while data was still in place")

    monkeypatch.setattr("zerg.routers.user_data.request_workspace_removal", must_not_run)

    response = _delete_account(live_catalog_client, _cookie(live_catalog, owner), confirmation=EMAIL)

    body = response.json()
    assert response.status_code == 200, response.text
    assert body["complete"] is False
    assert body["workspace_removal"] == "failed" and "Retry" in body["workspace_removal_detail"]
    assert {t["name"]: t["state"] for t in body["tiers"]}["archive_database"] == "incomplete"


def test_exports_are_owner_only_and_need_a_recent_sign_in(live_catalog, live_catalog_client, owner):  # noqa: F811
    stranger = live_catalog.create_user("stranger@delete.test")
    refused = live_catalog_client.post("/user-data/exports", cookies=_cookie(live_catalog, owner, login=False))
    assert refused.status_code == 403 and refused.json()["detail"]["code"] == "reauth_required"
    assert live_catalog_client.post("/user-data/exports").status_code in {401, 403}

    started = live_catalog_client.post("/user-data/exports", cookies=_cookie(live_catalog, owner))
    assert started.status_code == 202, started.text
    export_id = started.json()["export_id"]

    other = _cookie(live_catalog, stranger, email="stranger@delete.test")
    assert live_catalog_client.get(f"/user-data/exports/{export_id}", cookies=other).status_code == 404
    assert live_catalog_client.get(f"/user-data/exports/{export_id}/download", cookies=other).status_code == 404
    assert live_catalog_client.get("/user-data/exports", cookies=other).json() == []
    assert live_catalog_client.get("/user-data/exports/..%2f..%2fetc", cookies=_cookie(live_catalog, owner)).status_code == 404
