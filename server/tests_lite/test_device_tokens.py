"""Tests for device-token validation hot-path behavior."""

from __future__ import annotations

import os
from datetime import UTC
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import pytest
from fastapi import HTTPException
from fastapi.testclient import TestClient
from sqlalchemy import inspect as sa_inspect

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.auth.catalog_gateway import AUTH_CATALOG_ATTEMPT_TIMEOUT_SECONDS
from zerg.database import Base
from zerg.database import get_db
from zerg.database import make_engine
from zerg.database import make_sessionmaker
from zerg.dependencies.agents_auth import _validate_device_token_for_request
from zerg.dependencies.auth import _auth_compat_db
from zerg.dependencies.auth import get_current_user
from zerg.main import api_app
from zerg.models.device_token import DeviceToken
from zerg.models.models import User
from zerg.routers.device_tokens import generate_device_token
from zerg.routers.device_tokens import hash_token
from zerg.routers.device_tokens import validate_device_token


def _make_db(tmp_path):
    db_path = tmp_path / "test_device_tokens.db"
    engine = make_engine(f"sqlite:///{db_path}")
    Base.metadata.create_all(bind=engine)
    return make_sessionmaker(engine)


def _setup_app(tmp_path):
    factory = _make_db(tmp_path)

    def _override_db():
        db = factory()
        try:
            yield db
        finally:
            db.close()

    def _override_user():
        return SimpleNamespace(id=1, email="alice@example.com", role="ADMIN")

    api_app.dependency_overrides[get_db] = _override_db
    api_app.dependency_overrides[_auth_compat_db] = _override_db
    api_app.dependency_overrides[get_current_user] = _override_user

    with factory() as db:
        user = User(id=1, email="alice@example.com", role="ADMIN")
        db.add(user)
        db.commit()

    def _cleanup():
        api_app.dependency_overrides.pop(get_db, None)
        api_app.dependency_overrides.pop(_auth_compat_db, None)
        api_app.dependency_overrides.pop(get_current_user, None)

    return factory, _cleanup


def test_validate_device_token_skips_last_used_write_when_serializer_configured(tmp_path):
    """Hot-path validation should stay read-only when the write serializer is active."""
    factory = _make_db(tmp_path)
    plain_token = generate_device_token()

    with factory() as db:
        user = User(id=1, email="alice@example.com", role="ADMIN")
        db.add(user)
        db.commit()

        device_token = DeviceToken(
            owner_id=user.id,
            device_id="test-device",
            token_hash=hash_token(plain_token),
        )
        db.add(device_token)
        db.commit()
        token_id = device_token.id

    class _FakeSerializer:
        is_configured = True

    with (
        factory() as db,
        patch("zerg.routers.device_tokens.get_write_serializer", return_value=_FakeSerializer()),
    ):
        validated = validate_device_token(plain_token, db)
        assert validated is not None

    with factory() as db:
        stored = db.query(DeviceToken).filter(DeviceToken.id == token_id).first()
        assert stored is not None
        assert stored.last_used_at is None


def test_validate_device_token_stays_read_only_in_archive_get_helper(tmp_path):
    factory = _make_db(tmp_path)
    plain_token = generate_device_token()

    with factory() as db:
        user = User(id=1, email="alice@example.com", role="ADMIN")
        db.add(user)
        db.commit()
        db.add(DeviceToken(owner_id=user.id, device_id="archive-reader", token_hash=hash_token(plain_token)))
        db.commit()

    class _FakeSerializer:
        is_configured = False

    with (
        factory() as db,
        patch("zerg.routers.device_tokens.archive_database_is_read_only", return_value=True),
        patch("zerg.routers.device_tokens.get_write_serializer", return_value=_FakeSerializer()),
    ):
        validated = validate_device_token(plain_token, db)
        assert validated is not None
        assert validated.last_used_at is None


def test_agents_token_validation_returns_detached_device_token(tmp_path):
    """Agents auth should not keep its validation DB session checked out."""
    factory = _make_db(tmp_path)
    plain_token = generate_device_token()

    with factory() as db:
        user = User(id=1, email="alice@example.com", role="ADMIN")
        db.add(user)
        db.commit()

        device_token = DeviceToken(
            owner_id=user.id,
            device_id="cinder",
            token_hash=hash_token(plain_token),
        )
        db.add(device_token)
        db.commit()

    class _FakeSerializer:
        is_configured = True

    with (
        patch("zerg.dependencies.agents_auth.get_session_factory", return_value=factory),
        patch("zerg.routers.device_tokens.get_write_serializer", return_value=_FakeSerializer()),
    ):
        validated = _validate_device_token_for_request(plain_token)

    assert validated is not None
    assert validated.owner_id == 1
    assert validated.device_id == "cinder"
    assert sa_inspect(validated).detached


def test_production_agents_token_validation_uses_catalogd_without_opening_db():
    plain_token = generate_device_token()
    observed: dict = {}
    now = datetime.now(UTC)

    def catalog_call(socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        observed.update(
            socket_path=socket_path,
            method=method,
            params=params,
            timeout_seconds=timeout_seconds,
        )
        return {
            "valid": True,
            "commit_seq": "9",
            "token": {
                "id": "token-1",
                "owner_id": 1,
                "device_id": "cinder",
                "created_at": now.isoformat(),
                "last_used_at": now.isoformat(),
                "revoked_at": None,
            },
        }

    with (
        patch("zerg.dependencies.agents_auth.live_store_configured", return_value=True),
        patch("zerg.dependencies.agents_auth.get_settings", return_value=SimpleNamespace(testing=False)),
        patch("zerg.dependencies.agents_auth.get_session_factory", side_effect=AssertionError("must not open DB")),
        patch("zerg.auth.catalog_gateway.call_catalogd_sync", side_effect=catalog_call),
        patch(
            "zerg.auth.catalog_gateway.catalogd_paths",
            return_value=(Path("/data/longhouse-live.db"), Path("/data/.catalogd/catalogd.sock")),
        ),
    ):
        validated = _validate_device_token_for_request(plain_token)

    assert validated is not None
    assert validated.owner_id == 1
    assert validated.device_id == "cinder"
    assert observed["method"] == "auth.device.resolve.v2"
    assert observed["params"]["token_hash"] == hash_token(plain_token)
    assert observed["params"]["touch_last_used"] is True  # idle expiry renews on use
    assert observed["params"]["touch_interval_seconds"] == 3600
    assert observed["timeout_seconds"] == AUTH_CATALOG_ATTEMPT_TIMEOUT_SECONDS


class _CatalogTokenStore:
    """catalogd's auth.device.resolve.v2, counting calls; `revoked` answers invalid."""

    def __init__(self) -> None:
        self.calls = 0
        self.revoked = False
        self.during_call = None

    def __call__(self, socket_path, method, *, params, timeout_seconds, deadline_mono_ns=None):
        assert method == "auth.device.resolve.v2"
        self.calls += 1
        valid = not self.revoked
        if self.during_call is not None:
            self.during_call()
        if not valid:
            return {"valid": False, "commit_seq": "9"}
        return {
            "valid": True,
            "commit_seq": "9",
            "token": {
                "id": "00000000-0000-4000-8000-000000000001",
                "owner_id": 1,
                "device_id": "cinder",
                "created_at": datetime.now(UTC).isoformat(),
                "last_used_at": None,
                "revoked_at": None,
            },
        }


def _production_token_validation(store: _CatalogTokenStore):
    from contextlib import ExitStack

    stack = ExitStack()
    for target in (
        patch("zerg.dependencies.agents_auth.live_store_configured", return_value=True),
        patch("zerg.dependencies.agents_auth.get_settings", return_value=SimpleNamespace(testing=False)),
        patch("zerg.auth.catalog_gateway.call_catalogd_sync", side_effect=store),
        patch(
            "zerg.auth.catalog_gateway.catalogd_paths",
            return_value=(Path("/data/longhouse-live.db"), Path("/data/.catalogd/catalogd.sock")),
        ),
    ):
        stack.enter_context(target)
    return stack


def test_a_valid_device_token_is_resolved_once_per_cache_window(monkeypatch):
    import zerg.dependencies.agents_auth as agents_auth

    agents_auth.invalidate_device_token_cache()
    store = _CatalogTokenStore()
    token = generate_device_token()
    clock = [1_000.0]
    monkeypatch.setattr(agents_auth.time, "monotonic", lambda: clock[0])
    with _production_token_validation(store):
        first = _validate_device_token_for_request(token)
        second = _validate_device_token_for_request(token)
        assert store.calls == 1
        assert first is not second  # each request gets its own row object
        assert (second.id, second.owner_id, second.device_id, second.token_hash) == (
            first.id,
            first.owner_id,
            first.device_id,
            hash_token(token),
        )
        clock[0] += agents_auth._DEVICE_TOKEN_CACHE_TTL_SECONDS
        assert _validate_device_token_for_request(token) is not None
        assert store.calls == 2
        # An unknown token is never cached as valid, and its rejection is not cached either.
        store.revoked = True
        other = generate_device_token()
        assert _validate_device_token_for_request(other) is None
        assert _validate_device_token_for_request(other) is None
        assert store.calls == 4


def test_revoking_a_device_token_ends_its_cached_validity_at_once(tmp_path):
    import zerg.dependencies.agents_auth as agents_auth

    agents_auth.invalidate_device_token_cache()
    factory, cleanup = _setup_app(tmp_path)
    store = _CatalogTokenStore()
    token = generate_device_token()
    token_id = "00000000-0000-4000-8000-000000000001"

    class _CatalogClient:
        async def call(self, method, params, *, timeout_seconds):
            store.revoked = True
            return {"found": True, "changed": True, "token_id": token_id, "commit_seq": "11"}

    try:
        with _production_token_validation(store):
            assert _validate_device_token_for_request(token) is not None
            with (
                patch("zerg.routers.device_tokens.live_store_configured", return_value=True),
                patch("zerg.routers.device_tokens.get_settings", return_value=SimpleNamespace(testing=False)),
                patch("zerg.services.catalogd_supervisor.get_catalogd_client", return_value=_CatalogClient()),
            ):
                response = TestClient(api_app).delete(f"/devices/tokens/{token_id}")
            assert response.status_code == 204, response.text
            assert _validate_device_token_for_request(token) is None
            assert store.calls == 2
    finally:
        cleanup()


def test_a_check_that_raced_a_revoke_is_not_cached():
    import zerg.dependencies.agents_auth as agents_auth

    agents_auth.invalidate_device_token_cache()
    store = _CatalogTokenStore()
    token = generate_device_token()
    # The revoke commits after catalogd answered this check "valid".
    store.during_call = agents_auth.invalidate_device_token_cache
    with _production_token_validation(store):
        assert _validate_device_token_for_request(token) is not None
        store.during_call = None
        store.revoked = True
        assert _validate_device_token_for_request(token) is None
        assert store.calls == 2


def test_production_agents_token_validation_maps_catalog_failure_to_typed_503():
    from zerg.catalogd.client import CatalogUnavailable

    with (
        patch("zerg.dependencies.agents_auth.live_store_configured", return_value=True),
        patch("zerg.dependencies.agents_auth.get_settings", return_value=SimpleNamespace(testing=False)),
        patch("zerg.auth.catalog_gateway.call_catalogd_sync", side_effect=CatalogUnavailable("down")),
        patch(
            "zerg.auth.catalog_gateway.catalogd_paths",
            return_value=(Path("/data/longhouse-live.db"), Path("/data/.catalogd/catalogd.sock")),
        ),
        pytest.raises(HTTPException) as exc_info,
    ):
        _validate_device_token_for_request(generate_device_token())

    assert exc_info.value.status_code == 503
    assert exc_info.value.detail["code"] == "catalog_unavailable"


def test_create_device_token_routes_write_through_serializer(tmp_path):
    factory, cleanup = _setup_app(tmp_path)
    serializer_labels: list[str] = []

    class _FakeSerializer:
        is_configured = True

        async def execute_or_direct(self, fn, fallback_db, *, label="", auto_commit=True):
            serializer_labels.append(label)
            result = fn(fallback_db)
            if auto_commit:
                fallback_db.commit()
            return result

    with patch("zerg.routers.device_tokens.get_write_serializer", return_value=_FakeSerializer()):
        client = TestClient(api_app)
        response = client.post("/devices/tokens", json={"device_id": "macbook"})

    assert response.status_code == 201, response.text
    assert serializer_labels == ["device-token-create"]

    with factory() as db:
        token = db.query(DeviceToken).filter(DeviceToken.device_id == "macbook").first()
        assert token is not None
        assert token.created_at is not None
        assert token.revoked_at is None

    cleanup()


def test_production_create_routes_mutation_through_catalogd(tmp_path):
    _factory, cleanup = _setup_app(tmp_path)
    observed: dict = {}
    now = datetime.now(UTC)

    class _CatalogClient:
        async def call(self, method, params, *, timeout_seconds):
            observed.update(method=method, params=params, timeout_seconds=timeout_seconds)
            return {
                "created": True,
                "exact_replay": False,
                "limit_exceeded": False,
                "token_id": params["token_id"],
                "device_id": params["device_id"],
                "created_at": now.isoformat(),
                "commit_seq": "12",
            }

    with (
        patch("zerg.routers.device_tokens.live_store_configured", return_value=True),
        patch("zerg.routers.device_tokens.get_settings", return_value=SimpleNamespace(testing=False)),
        patch("zerg.services.catalogd_supervisor.get_catalogd_client", return_value=_CatalogClient()),
        patch("zerg.routers.device_tokens.get_write_serializer", side_effect=AssertionError("must not mutate in API")),
    ):
        client = TestClient(api_app)
        response = client.post("/devices/tokens", json={"device_id": "cinder"})

    assert response.status_code == 201, response.text
    assert response.json()["device_id"] == "cinder"
    assert response.json()["token"].startswith("zdt_")
    assert observed["method"] == "auth.device.create.v2"
    assert observed["params"]["owner_id"] == 1
    assert observed["params"]["device_id"] == "cinder"
    assert observed["params"]["token_hash"] == hash_token(response.json()["token"])
    assert observed["timeout_seconds"] == 1.0
    cleanup()


def test_production_list_routes_read_through_catalogd(tmp_path):
    _factory, cleanup = _setup_app(tmp_path)
    now = datetime.now(UTC)
    observed: dict = {}

    class _CatalogClient:
        async def call(self, method, params):
            observed.update(method=method, params=params)
            return {
                "commit_seq": "10",
                "tokens": [
                    {
                        "id": "00000000-0000-4000-8000-000000000001",
                        "device_id": "cinder",
                        "created_at": now.isoformat(),
                        "last_used_at": None,
                        "revoked_at": None,
                        "is_valid": True,
                    }
                ],
                "total": 1,
            }

    with (
        patch("zerg.routers.device_tokens.live_store_configured", return_value=True),
        patch("zerg.routers.device_tokens.get_settings", return_value=SimpleNamespace(testing=False)),
        patch("zerg.services.catalogd_supervisor.get_catalogd_client", return_value=_CatalogClient()),
    ):
        client = TestClient(api_app)
        response = client.get("/devices/tokens")

    assert response.status_code == 200, response.text
    assert response.json()["total"] == 1
    assert response.json()["tokens"][0]["device_id"] == "cinder"
    assert observed == {
        "method": "auth.device.list.v2",
        "params": {"owner_id": 1, "include_revoked": False},
    }
    cleanup()


def test_revoke_device_token_routes_write_through_serializer(tmp_path):
    factory, cleanup = _setup_app(tmp_path)
    serializer_labels: list[str] = []

    with factory() as db:
        token = DeviceToken(owner_id=1, device_id="macbook", token_hash=hash_token(generate_device_token()))
        db.add(token)
        db.commit()
        token_id = token.id

    class _FakeSerializer:
        is_configured = True

        async def execute_or_direct(self, fn, fallback_db, *, label="", auto_commit=True):
            serializer_labels.append(label)
            result = fn(fallback_db)
            if auto_commit:
                fallback_db.commit()
            return result

    with patch("zerg.routers.device_tokens.get_write_serializer", return_value=_FakeSerializer()):
        client = TestClient(api_app)
        response = client.delete(f"/devices/tokens/{token_id}")

    assert response.status_code == 204, response.text
    assert serializer_labels == ["device-token-revoke"]

    with factory() as db:
        stored = db.query(DeviceToken).filter(DeviceToken.id == token_id).first()
        assert stored is not None
        assert stored.revoked_at is not None

    cleanup()


def test_production_revoke_routes_mutation_through_catalogd(tmp_path):
    factory, cleanup = _setup_app(tmp_path)
    token_id = "00000000-0000-4000-8000-000000000001"
    observed: dict = {}

    class _CatalogClient:
        async def call(self, method, params, *, timeout_seconds):
            observed.update(method=method, params=params, timeout_seconds=timeout_seconds)
            return {
                "found": True,
                "changed": True,
                "token_id": token_id,
                "revoked_at": datetime.now(UTC).isoformat(),
                "commit_seq": "11",
            }

    with (
        patch("zerg.routers.device_tokens.live_store_configured", return_value=True),
        patch("zerg.routers.device_tokens.get_settings", return_value=SimpleNamespace(testing=False)),
        patch("zerg.services.catalogd_supervisor.get_catalogd_client", return_value=_CatalogClient()),
        patch("zerg.routers.device_tokens.get_write_serializer", side_effect=AssertionError("must not mutate in API")),
    ):
        client = TestClient(api_app)
        response = client.delete(f"/devices/tokens/{token_id}")

    assert response.status_code == 204, response.text
    assert observed == {
        "method": "auth.device.revoke.v2",
        "params": {"owner_id": 1, "token_id": token_id},
        "timeout_seconds": 1.0,
    }
    cleanup()


def _pkce_pair() -> tuple[str, str]:
    import base64
    import hashlib
    import secrets

    verifier = secrets.token_urlsafe(32)
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    return verifier, challenge


class _DirectSerializer:
    is_configured = True

    async def execute_or_direct(self, fn, fallback_db, *, label="", auto_commit=True):
        result = fn(fallback_db)
        if auto_commit:
            fallback_db.commit()
        return result


def test_browser_connect_mints_only_when_the_cli_redeems_its_code(tmp_path):
    """Approving in the browser creates a code, not a token; the CLI's verifier turns it into one."""
    factory, cleanup = _setup_app(tmp_path)
    verifier, challenge = _pkce_pair()
    try:
        with patch("zerg.routers.device_tokens.get_write_serializer", return_value=_DirectSerializer()):
            client = TestClient(api_app)
            approved = client.post("/devices/connect-codes", json={"device_id": "This Mac", "code_challenge": challenge})
            assert approved.status_code == 201, approved.text
            assert "token" not in approved.json()
            with factory() as db:
                assert db.query(DeviceToken).count() == 0

            redeemed = client.post("/devices/connect-codes/redeem", json={"code": approved.json()["code"], "code_verifier": verifier})
            assert redeemed.status_code == 201, redeemed.text
            token = redeemed.json()["token"]
            assert token.startswith("zdt_")
            with factory() as db:
                stored = db.query(DeviceToken).one()
                assert (stored.owner_id, stored.device_id, stored.token_hash) == (1, "This Mac", hash_token(token))

            replay = client.post("/devices/connect-codes/redeem", json={"code": approved.json()["code"], "code_verifier": verifier})
            assert replay.status_code == 400
            with factory() as db:
                assert db.query(DeviceToken).count() == 1
    finally:
        cleanup()


def test_browser_connect_code_is_spent_by_a_wrong_verifier(tmp_path):
    factory, cleanup = _setup_app(tmp_path)
    verifier, challenge = _pkce_pair()
    other_verifier, _ = _pkce_pair()
    try:
        client = TestClient(api_app)
        code = client.post("/devices/connect-codes", json={"device_id": "This Mac", "code_challenge": challenge}).json()["code"]
        assert client.post("/devices/connect-codes/redeem", json={"code": code, "code_verifier": other_verifier}).status_code == 400
        # One guess spends the code, so the right verifier afterwards gets nothing either.
        assert client.post("/devices/connect-codes/redeem", json={"code": code, "code_verifier": verifier}).status_code == 400
        with factory() as db:
            assert db.query(DeviceToken).count() == 0
    finally:
        cleanup()


def test_browser_connect_redeem_refuses_a_non_rfc7636_verifier_without_spending_the_code(tmp_path):
    factory, cleanup = _setup_app(tmp_path)
    verifier, challenge = _pkce_pair()
    try:
        with patch("zerg.routers.device_tokens.get_write_serializer", return_value=_DirectSerializer()):
            client = TestClient(api_app)
            code = client.post("/devices/connect-codes", json={"device_id": "This Mac", "code_challenge": challenge}).json()["code"]
            assert client.post("/devices/connect-codes/redeem", json={"code": code, "code_verifier": "é" * 43}).status_code == 422
            assert client.post("/devices/connect-codes/redeem", json={"code": code, "code_verifier": verifier}).status_code == 201
    finally:
        cleanup()


def test_browser_connect_code_expires(tmp_path):
    factory, cleanup = _setup_app(tmp_path)
    verifier, challenge = _pkce_pair()
    try:
        client = TestClient(api_app)
        code = client.post("/devices/connect-codes", json={"device_id": "This Mac", "code_challenge": challenge}).json()["code"]
        with patch("zerg.routers.device_tokens.time.monotonic", return_value=10**12):
            assert client.post("/devices/connect-codes/redeem", json={"code": code, "code_verifier": verifier}).status_code == 400
        with factory() as db:
            assert db.query(DeviceToken).count() == 0
    finally:
        cleanup()


def test_browser_connect_code_requires_a_signed_in_owner(tmp_path):
    _factory, cleanup = _setup_app(tmp_path)
    api_app.dependency_overrides.pop(get_current_user, None)
    _, challenge = _pkce_pair()
    try:
        with patch("zerg.dependencies.auth.AUTH_DISABLED", False):
            response = TestClient(api_app).post("/devices/connect-codes", json={"device_id": "This Mac", "code_challenge": challenge})
        assert response.status_code == 401
    finally:
        cleanup()
