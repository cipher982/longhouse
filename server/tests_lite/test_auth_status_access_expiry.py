"""/auth/status tells the page when its HttpOnly access cookie lapses.

Without it the page learned of expiry only from a 401: the first request after
the cookie expired (the presence heartbeat, ten minutes after sign-in) failed
before anything refreshed it.
"""

from __future__ import annotations

import os
import time
from datetime import timedelta
from types import SimpleNamespace

from fastapi import Response
from starlette.requests import Request

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.auth.session_tokens import _issue_access_token  # noqa: E402
from zerg.routers import auth_browser  # noqa: E402


def _request(*, cookie: str | None = None, authorization: str | None = None) -> Request:
    headers: list[tuple[bytes, bytes]] = [(b"host", b"testserver")]
    if cookie is not None:
        headers.append((b"cookie", f"longhouse_session={cookie}".encode()))
    if authorization is not None:
        headers.append((b"authorization", authorization.encode()))
    scope = {
        "type": "http",
        "method": "GET",
        "scheme": "http",
        "path": "/api/auth/status",
        "headers": headers,
        "query_string": b"",
        "server": ("testserver", 80),
        "client": ("127.0.0.1", 1234),
    }
    return Request(scope)


_USER = SimpleNamespace(id=1, email="owner@example.com")


def test_status_reports_seconds_left_on_the_access_cookie():
    token = _issue_access_token(1, "owner@example.com", expires_delta=timedelta(seconds=300))
    body = auth_browser.auth_status(Response(), _request(cookie=token), user=_USER)
    assert body["authenticated"] is True
    assert 295 <= body["access_expires_in"] <= 300


def test_status_never_reports_a_negative_remainder():
    token = _issue_access_token(1, "owner@example.com", expires_delta=timedelta(seconds=-30))
    body = auth_browser.auth_status(Response(), _request(cookie=token), user=_USER)
    assert body["access_expires_in"] == 0


def test_status_has_no_cookie_expiry_without_a_cookie_or_with_a_bearer():
    assert auth_browser.auth_status(Response(), _request(), user=_USER)["access_expires_in"] is None
    token = _issue_access_token(1, "owner@example.com")
    bearer = auth_browser.auth_status(Response(), _request(cookie=token, authorization="Bearer zdt_x"), user=_USER)
    assert bearer["access_expires_in"] is None


def test_signed_out_status_is_unchanged():
    assert auth_browser.auth_status(Response(), _request(), user=None) == {"authenticated": False, "user": None}


def test_expiry_helper_reads_exp_and_rejects_garbage():
    from zerg.auth.session_tokens import unverified_token_expiry

    token = _issue_access_token(1, "owner@example.com", expires_delta=timedelta(seconds=60))
    expires_at = unverified_token_expiry(token)
    assert expires_at is not None and abs(expires_at - (time.time() + 60)) < 5
    assert unverified_token_expiry("not-a-jwt") is None
    assert unverified_token_expiry(None) is None
