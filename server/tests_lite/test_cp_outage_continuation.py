"""A signed-in hosted session keeps working while the control plane is unreachable."""

from __future__ import annotations

import json
import os
import time

os.environ.setdefault("AUTH_DISABLED", "1")
os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("FERNET_SECRET", "MDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDA=")
os.environ.setdefault("JWT_SECRET", "test-jwt-secret-1234")

import jwt
import pytest
from cryptography.hazmat.primitives.asymmetric import rsa
from fastapi import HTTPException
from jwt.algorithms import RSAAlgorithm

from zerg.auth import cp_continuation
from zerg.auth import cp_jwks
from zerg.auth.strategy import HostedCPAuthStrategy
from zerg.routers import auth_sso

ISSUER = "https://control.example.test"
TENANT = "tenant01"
_KEY = rsa.generate_private_key(public_exponent=65537, key_size=2048)
_JWK = {**json.loads(RSAAlgorithm.to_jwk(_KEY.public_key())), "kid": "k1"}


@pytest.fixture(autouse=True)
def _isolated(tmp_path, monkeypatch):
    monkeypatch.setattr(cp_continuation, "_state_path", lambda: tmp_path / "continuation.json")
    monkeypatch.setattr(cp_jwks, "_jwks_persist_path", lambda: tmp_path / "jwks.json")
    monkeypatch.setattr(cp_jwks, "_control_plane_url", lambda: ISSUER)
    cp_jwks.clear_jwks_cache()
    yield
    cp_jwks.clear_jwks_cache()


def _token(*, sid: str = "sid-1", jti: str = "jti-1", exp_in: int = 600, sub: str = "7") -> str:
    now = int(time.time())
    return jwt.encode(
        {
            "iss": ISSUER,
            "aud": TENANT,
            "sub": sub,
            "email": "owner@example.test",
            "email_verified": True,
            "iat": now - 5,
            "exp": now + exp_in,
            "jti": jti,
            "sid": sid,
            "typ": "access",
        },
        _KEY,
        algorithm="RS256",
        headers={"kid": "k1"},
    )


def _remember(refresh: str = "lhr_current", **kw) -> None:
    cp_continuation.remember(
        refresh_token=refresh,
        runtime_token=kw.get("runtime_token", "cp.jwt"),
        session_id=kw.get("sid", "sid-1"),
        token_id=kw.get("jti", "jti-1"),
        cp_user_id=7,
        refresh_expires_at=kw.get("refresh_expires_at", "2099-01-01T00:00:00+00:00"),
        now=kw.get("now"),
    )


def _sustained_outage(now: float | None = None) -> None:
    """The CP has been failing since a little over the grace period ago."""
    now = time.time() if now is None else now
    assert cp_continuation.continue_session("lhr_probe", now=now - cp_continuation.OUTAGE_GRACE_SECONDS - 1) is None


def test_outage_grant_extends_only_the_current_token_of_a_vouched_session():
    _remember()
    _sustained_outage()
    assert not cp_continuation.grant_allows(session_id="sid-1", token_id="jti-1", cp_user_id=7)
    payload = cp_continuation.continue_session("lhr_current")
    assert payload["runtime_token"] == "cp.jwt" and payload["refresh_token"] == "lhr_current"
    assert 0 < payload["expires_in"] <= cp_continuation.GRANT_SECONDS
    assert cp_continuation.grant_allows(session_id="sid-1", token_id="jti-1", cp_user_id=7)
    assert not cp_continuation.grant_allows(session_id="sid-1", token_id="older-jti", cp_user_id=7)
    assert not cp_continuation.grant_allows(session_id="sid-2", token_id="jti-1", cp_user_id=7)
    assert not cp_continuation.grant_allows(session_id="sid-1", token_id="jti-1", cp_user_id=8)
    # A refresh token the tenant did not hand out last is not continued.
    assert cp_continuation.continue_session("lhr_previous") is None


def test_grant_lapses_without_refreshes_and_never_outlives_the_window():
    now = time.time()
    _remember(now=now - cp_continuation.CONTINUATION_SECONDS + 60)
    _sustained_outage(now)
    payload = cp_continuation.continue_session("lhr_current", now=now)
    assert payload["expires_in"] <= 60  # capped by the window, not a full grant
    assert not cp_continuation.grant_allows(session_id="sid-1", token_id="jti-1", cp_user_id=7, now=now + 120)
    assert cp_continuation.continue_session("lhr_current", now=now + 120) is None


def test_grant_never_outlives_the_cp_refresh_expiry():
    _remember(refresh_expires_at="2000-01-01T00:00:00+00:00")
    _sustained_outage()
    assert cp_continuation.continue_session("lhr_current") is None


def test_logout_and_cp_rejection_forget_the_session():
    _remember()
    _sustained_outage()
    cp_continuation.forget(refresh_token="lhr_current")
    assert cp_continuation.continue_session("lhr_current") is None


@pytest.mark.parametrize(
    ("error", "continued"),
    [
        (HTTPException(status_code=502, detail={"code": "cp_unavailable"}), True),
        (HTTPException(status_code=503, detail={"code": "cp_unavailable"}), True),
        (HTTPException(status_code=502, detail="Bad Gateway"), True),
        (HTTPException(status_code=502, detail={"code": "cp_contract_invalid"}), False),
        (HTTPException(status_code=401, detail="Refresh token revoked"), False),
    ],
)
def test_refresh_continues_only_through_an_outage(monkeypatch, error, continued):
    _remember()
    _sustained_outage()

    def unreachable(**_kw):
        raise error

    monkeypatch.setattr(auth_sso, "_refresh_through_control_plane", unreachable)
    settings = type("S", (), {"control_plane_url": ISSUER})()
    if continued:
        payload = auth_sso._refresh_native_session_payload(settings=settings, refresh_token="lhr_current")
        assert payload["continued_without_control_plane"] is True
    else:
        with pytest.raises(HTTPException):
            auth_sso._refresh_native_session_payload(settings=settings, refresh_token="lhr_current")
    # A 4xx from the CP means revoked: the session is gone even for a later outage.
    if error.status_code == 401:
        _remember(refresh="lhr_other", sid="sid-2")
        _sustained_outage()
        assert cp_continuation.continue_session("lhr_current") is None


def test_one_cp_failure_is_not_an_outage():
    now = time.time()
    _remember(now=now)
    grace = cp_continuation.OUTAGE_GRACE_SECONDS
    # A single 5xx or timeout, and more of them inside the grace period, grant nothing.
    assert cp_continuation.continue_session("lhr_current", now=now) is None
    assert cp_continuation.continue_session("lhr_current", now=now + grace - 1) is None
    assert cp_continuation.continue_session("lhr_current", now=now + grace) is not None

    # A good CP answer ends the outage; the count starts again.
    _remember(now=now + grace + 10)
    assert cp_continuation.continue_session("lhr_current", now=now + grace + 20) is None

    # Failures further apart than the gap are separate blips, not one outage.
    later = now + grace + 20 + cp_continuation.OUTAGE_GAP_SECONDS + 1
    assert cp_continuation.continue_session("lhr_current", now=later) is None
    assert cp_continuation.continue_session("lhr_current", now=later + grace) is not None


def test_cp_rejection_ends_the_outage_count(monkeypatch):
    _remember()
    _remember(refresh="lhr_other", sid="sid-2")
    _sustained_outage()

    def rejected(**_kw):
        raise HTTPException(status_code=401, detail="Refresh token revoked")

    monkeypatch.setattr(auth_sso, "_refresh_through_control_plane", rejected)
    settings = type("S", (), {"control_plane_url": ISSUER})()
    with pytest.raises(HTTPException):
        auth_sso._refresh_native_session_payload(settings=settings, refresh_token="lhr_current")
    # The CP answered, so the other session's next failed refresh is a fresh blip.
    assert cp_continuation.continue_session("lhr_other") is None


def test_state_file_holds_no_usable_credential(tmp_path):
    _remember(runtime_token="cp.access.jwt.secret")
    stored = (tmp_path / "continuation.json").read_text()
    assert "cp.access.jwt.secret" not in stored
    assert "lhr_current" not in stored
    _sustained_outage()
    # Only the client presenting the refresh token gets the access token back.
    assert cp_continuation.continue_session("lhr_current")["runtime_token"] == "cp.access.jwt.secret"


def _strategy(monkeypatch) -> HostedCPAuthStrategy:
    strategy = HostedCPAuthStrategy.__new__(HostedCPAuthStrategy)
    strategy._audience = TENANT
    monkeypatch.setattr("zerg.auth.strategy._legacy_auth_allowed", lambda db: False)
    monkeypatch.setattr("zerg.auth.catalog_gateway.resolve_control_plane_user", lambda claims: claims)
    return strategy


def test_expired_token_is_accepted_only_under_its_live_grant(monkeypatch):
    cp_jwks._jwks_cache[ISSUER] = (time.time() + 300, {"k1": _JWK})
    strategy = _strategy(monkeypatch)
    expired = _token(exp_in=-30)
    with pytest.raises(cp_jwks.CPTokenExpired):
        cp_jwks.verify_runtime_token(expired, audience=TENANT)
    with pytest.raises(HTTPException) as exc:
        strategy._user_from_token(expired, None)
    assert exc.value.status_code == 401

    _remember(runtime_token=expired)
    _sustained_outage()
    assert cp_continuation.continue_session("lhr_current") is not None
    claims = strategy._user_from_token(expired, None)
    assert claims.device_session_id == "sid-1"
    # Another expired token of the same session (an older one) is still refused.
    with pytest.raises(HTTPException):
        strategy._user_from_token(_token(exp_in=-30, jti="jti-old"), None)
    # A live token verifies as before.
    assert cp_jwks.verify_runtime_token(_token(), audience=TENANT).token_id == "jti-1"


def test_jwks_survive_a_restart_during_an_outage(monkeypatch):
    class Response:
        status_code = 200

        def raise_for_status(self):
            return None

        def json(self):
            return {"keys": [_JWK]}

    monkeypatch.setattr(cp_jwks.httpx, "get", lambda *a, **k: Response())
    assert "k1" in cp_jwks._fetch_jwks()
    cp_jwks.clear_jwks_cache()  # the tenant restarts

    def down(*a, **k):
        raise cp_jwks.httpx.ConnectError("control plane down")

    monkeypatch.setattr(cp_jwks.httpx, "get", down)
    assert "k1" in cp_jwks._fetch_jwks()
