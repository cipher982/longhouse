"""Device tokens: minting needs a recent sign-in, tokens expire when idle, owner can revoke all.

Runs on the live catalog harness, the production auth path.
"""

from __future__ import annotations

import os
import time
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace

import jwt
import pytest
from fastapi import HTTPException

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite.live_catalog_harness import LiveCatalog  # noqa: E402
from tests_lite.live_catalog_harness import live_catalog  # noqa: E402, F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: E402, F401
from zerg.auth import device_token_policy  # noqa: E402
from zerg.auth import recent_login  # noqa: E402
from zerg.auth import session_tokens  # noqa: E402
from zerg.auth.device_token_policy import DEVICE_TOKEN_EXPIRY_EPOCH  # noqa: E402
from zerg.auth.device_token_policy import DEVICE_TOKEN_MAX_IDLE  # noqa: E402
from zerg.auth.device_token_policy import device_token_expired  # noqa: E402
from zerg.auth.recent_login import require_recent_login  # noqa: E402

OWNER_EMAIL = "owner@step-up.test"
CHALLENGE = "A" * 43


def _owner(live: LiveCatalog) -> int:
    return live.create_user(OWNER_EMAIL)


def _cookie(live: LiveCatalog, owner: int, *, login: bool = True) -> dict[str, str]:
    return {"longhouse_session": live.browser_cookie(owner_id=owner, email=OWNER_EMAIL, login=login)}


def _aged_cookie(live: LiveCatalog, owner: int, *, seconds_ago: int) -> dict[str, str]:
    token = live.browser_cookie(owner_id=owner, email=OWNER_EMAIL, login=True)
    payload = jwt.decode(token, options={"verify_signature": False})
    payload["auth_time"] = int(time.time()) - seconds_ago
    return {"longhouse_session": session_tokens._encode_jwt(payload, session_tokens.JWT_SECRET)}


def _bearer(token: str) -> dict[str, str]:
    return {"Authorization": f"Bearer {token}"}


def _tokens(live: LiveCatalog, owner: int) -> list[dict]:
    return live.rpc("auth.device.list.v2", {"owner_id": owner, "include_revoked": True})["tokens"]


def _assert_reauth_required(response) -> None:
    assert response.status_code == 403, response.text
    assert response.json()["detail"]["code"] == "reauth_required"


# ---------------------------------------------------------------------------
# Step-up on minting
# ---------------------------------------------------------------------------


def test_fresh_login_can_mint_and_connect(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    cookies = _cookie(live_catalog, owner)

    minted = live_catalog_client.post("/devices/tokens", json={"device_id": "laptop"}, cookies=cookies)
    code = live_catalog_client.post("/devices/connect-codes", json={"device_id": "tablet", "code_challenge": CHALLENGE}, cookies=cookies)

    assert minted.status_code == 201, minted.text
    assert code.status_code == 201, code.text


def test_refreshed_session_cannot_mint_or_connect(live_catalog, live_catalog_client):  # noqa: F811
    """A refresh mints an access token without auth_time: a stolen session cannot create a standing credential."""

    owner = _owner(live_catalog)
    cookies = _cookie(live_catalog, owner, login=False)

    _assert_reauth_required(live_catalog_client.post("/devices/tokens", json={"device_id": "laptop"}, cookies=cookies))
    _assert_reauth_required(
        live_catalog_client.post("/devices/connect-codes", json={"device_id": "tablet", "code_challenge": CHALLENGE}, cookies=cookies)
    )
    assert _tokens(live_catalog, owner) == []


def test_old_login_cannot_mint(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    stale = _aged_cookie(live_catalog, owner, seconds_ago=recent_login.RECENT_LOGIN_MAX_AGE_SECONDS + 60)

    _assert_reauth_required(live_catalog_client.post("/devices/tokens", json={"device_id": "laptop"}, cookies=stale))


def test_refreshed_session_still_lists_and_revokes(live_catalog, live_catalog_client):  # noqa: F811
    """Step-up gates creating credentials, not managing or removing them."""

    owner = _owner(live_catalog)
    live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    cookies = _cookie(live_catalog, owner, login=False)

    assert live_catalog_client.get("/devices/tokens", cookies=cookies).status_code == 200
    assert live_catalog_client.post("/devices/machines/laptop/revoke", cookies=cookies).status_code == 200


def test_require_recent_login_unit(monkeypatch):
    monkeypatch.setattr(recent_login, "get_settings", lambda: SimpleNamespace(auth_disabled=False))
    request = SimpleNamespace(state=SimpleNamespace())
    require_recent_login(request, action="x")  # no session strategy ran (dev, test overrides)
    request.state.auth_time = None
    with pytest.raises(HTTPException) as refused:
        require_recent_login(request, action="x")
    assert refused.value.detail["code"] == "reauth_required"
    now = 1_000_000.0
    request.state.auth_time = int(now) - 30
    require_recent_login(request, action="x", now=now)
    request.state.auth_time = int(now) - 601
    with pytest.raises(HTTPException):
        require_recent_login(request, action="x", now=now)
    request.state.auth_time = int(now) + 3600  # a token from the future is not fresh
    with pytest.raises(HTTPException):
        require_recent_login(request, action="x", now=now)
    request.state.auth_time = True
    with pytest.raises(HTTPException):
        require_recent_login(request, action="x", now=now)


def test_refresh_issuance_has_no_auth_time_and_login_issuance_has():
    login = jwt.decode(session_tokens._issue_access_token(1, "a@b.c", login=True), options={"verify_signature": False})
    refresh = jwt.decode(session_tokens._issue_access_token(1, "a@b.c"), options={"verify_signature": False})
    assert isinstance(login["auth_time"], int)
    assert "auth_time" not in refresh


# ---------------------------------------------------------------------------
# Idle expiry
# ---------------------------------------------------------------------------


def test_policy_idle_clock():
    now = datetime(2027, 6, 1, tzinfo=timezone.utc)
    old = DEVICE_TOKEN_EXPIRY_EPOCH - timedelta(days=400)
    # Used recently: alive however old the token is.
    assert not device_token_expired(old, now - timedelta(days=1), now=now)
    # Unused for more than the limit: dead.
    assert device_token_expired(old, now - DEVICE_TOKEN_MAX_IDLE - timedelta(days=1), now=now)
    # Never used, created long ago, but the rule only started at the epoch.
    assert not device_token_expired(old, None, now=DEVICE_TOKEN_EXPIRY_EPOCH + timedelta(days=30))
    assert device_token_expired(old, None, now=DEVICE_TOKEN_EXPIRY_EPOCH + DEVICE_TOKEN_MAX_IDLE + timedelta(days=1))
    # Naive datetimes (SQLite) are read as UTC.
    assert not device_token_expired(datetime(2027, 5, 30), None, now=now)


def test_idle_token_stops_working_and_lists_invalid(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    assert live_catalog_client.get("/timeline/sessions", headers=_bearer(token)).status_code == 200

    monkeypatch.setattr(device_token_policy, "DEVICE_TOKEN_MAX_IDLE", timedelta(seconds=-1))

    assert live_catalog_client.get("/timeline/sessions", headers=_bearer(token)).status_code == 401
    (row,) = _tokens(live_catalog, owner)
    assert row["is_valid"] is False and row["revoked_at"] is None


def test_use_on_the_machine_surface_stamps_last_used(live_catalog, live_catalog_client):  # noqa: F811
    """Idle expiry renews on use, and the machine surface is where tokens are used."""

    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    assert _tokens(live_catalog, owner)[0]["last_used_at"] is None

    response = live_catalog_client.get("/agents/sessions", headers={"X-Agents-Token": token})

    assert response.status_code in (200, 404), response.text
    # The stamp is best effort and off the request path; give it a moment.
    deadline = time.monotonic() + 5
    while _tokens(live_catalog, owner)[0]["last_used_at"] is None and time.monotonic() < deadline:
        time.sleep(0.05)
    assert _tokens(live_catalog, owner)[0]["last_used_at"] is not None


# ---------------------------------------------------------------------------
# Revoke all
# ---------------------------------------------------------------------------


def test_owner_revokes_every_live_token(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    tokens = [live_catalog.create_device_token(owner_id=owner, device_id=name) for name in ("a", "b", "c")]
    cookies = _cookie(live_catalog, owner, login=False)

    response = live_catalog_client.post("/devices/tokens/revoke-all", cookies=cookies)

    assert response.status_code == 200, response.text
    assert response.json() == {"revoked": 3}
    assert all(row["is_valid"] is False for row in _tokens(live_catalog, owner))
    for token in tokens:
        assert live_catalog_client.get("/timeline/sessions", headers=_bearer(token)).status_code == 401
    assert live_catalog_client.post("/devices/tokens/revoke-all", cookies=cookies).json() == {"revoked": 0}


def test_device_token_cannot_revoke_all(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="a")
    live_catalog.create_device_token(owner_id=owner, device_id="b")

    response = live_catalog_client.post("/devices/tokens/revoke-all", headers=_bearer(token))

    assert response.status_code == 403, response.text
    assert all(row["is_valid"] for row in _tokens(live_catalog, owner))
