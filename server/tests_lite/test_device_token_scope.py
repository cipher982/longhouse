"""A device token is one machine's credential, not the owner's account.

Device tokens live in a plain file every agent session on the machine can read.
They authenticate that machine's work. They must not manage device tokens (a
stolen token could mint a replacement and outlive its own revocation), and the
identity they resolve to on user routes has to say which machine presented it
so routes can enforce that.

The route tests run on the live catalog harness, which is the production auth
path: JWT strategy, catalogd-backed device-token resolution, no overrides.
"""

from __future__ import annotations

import os
from types import SimpleNamespace
from uuid import uuid4

import pytest
from fastapi import HTTPException

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite.live_catalog_harness import LiveCatalog  # noqa: E402
from tests_lite.live_catalog_harness import live_catalog  # noqa: E402, F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: E402, F401
from zerg.auth.caller import Caller  # noqa: E402
from zerg.auth.device_scope import device_credential  # noqa: E402
from zerg.auth.device_scope import refuse_device_credential  # noqa: E402
from zerg.auth.device_scope import require_session_on_own_device  # noqa: E402
from zerg.auth.managed_session_tokens import ManagedSessionToken  # noqa: E402
from zerg.auth.principal import AuthenticatedUser  # noqa: E402
from zerg.auth.principal import DeviceTokenUser  # noqa: E402
from zerg.auth.strategy import JWTAuthStrategy  # noqa: E402
from zerg.database import Base  # noqa: E402
from zerg.database import make_engine  # noqa: E402
from zerg.database import make_sessionmaker  # noqa: E402
from zerg.models.device_token import DeviceToken  # noqa: E402
from zerg.models.models import User  # noqa: E402
from zerg.routers.device_tokens import generate_device_token  # noqa: E402
from zerg.routers.device_tokens import hash_token  # noqa: E402

OWNER_EMAIL = "owner@device-scope.test"


def _owner(live: LiveCatalog) -> int:
    return live.create_user(OWNER_EMAIL)


def _cookies(live: LiveCatalog, owner_id: int) -> dict[str, str]:
    return {"longhouse_session": live.browser_cookie(owner_id=owner_id, email=OWNER_EMAIL)}


def _bearer(token: str) -> dict[str, str]:
    return {"Authorization": f"Bearer {token}"}


def _tokens(live: LiveCatalog, owner_id: int) -> dict[str, dict]:
    listed = live.rpc("auth.device.list.v2", {"owner_id": owner_id, "include_revoked": True})
    return {str(row["device_id"]): row for row in listed["tokens"]}


def _assert_device_token_refused(response) -> None:
    assert response.status_code == 403, response.text
    assert response.json()["detail"]["code"] == "device_token_not_allowed"


# ---------------------------------------------------------------------------
# Device tokens cannot manage device tokens
# ---------------------------------------------------------------------------


def test_device_token_can_mint_a_per_run_token_that_revokes_itself(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")

    minted = live_catalog_client.post("/devices/tokens", json={"device_id": "qa-run"}, headers=_bearer(token))
    assert minted.status_code == 201, minted.text
    child = minted.json()

    by_parent = live_catalog_client.delete(f"/devices/tokens/{child['id']}", headers=_bearer(token))
    _assert_device_token_refused(by_parent)

    by_itself = live_catalog_client.delete(f"/devices/tokens/{child['id']}", headers=_bearer(child["token"]))
    assert by_itself.status_code == 204, by_itself.text
    tokens = _tokens(live_catalog, owner)
    assert tokens["laptop"]["is_valid"] is True
    assert tokens["qa-run"]["is_valid"] is False


def test_device_token_cannot_approve_a_device_connection(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")

    response = live_catalog_client.post(
        "/devices/connect-codes",
        json={"device_id": "laptop-2", "code_challenge": "A" * 43},
        headers=_bearer(token),
    )

    _assert_device_token_refused(response)


def test_device_token_cannot_list_or_read_device_tokens(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    token_id = _tokens(live_catalog, owner)["laptop"]["id"]

    _assert_device_token_refused(live_catalog_client.get("/devices/tokens", headers=_bearer(token)))
    _assert_device_token_refused(live_catalog_client.get(f"/devices/tokens/{token_id}", headers=_bearer(token)))


def test_device_token_cannot_revoke_another_machine(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    live_catalog.create_device_token(owner_id=owner, device_id="workstation")
    workstation_id = _tokens(live_catalog, owner)["workstation"]["id"]

    _assert_device_token_refused(live_catalog_client.delete(f"/devices/tokens/{workstation_id}", headers=_bearer(token)))
    _assert_device_token_refused(live_catalog_client.post("/devices/machines/workstation/revoke", headers=_bearer(token)))

    assert _tokens(live_catalog, owner)["workstation"]["is_valid"] is True


def test_device_token_can_revoke_itself_by_id(live_catalog, live_catalog_client):  # noqa: F811
    """The engine retires a token it redeemed but could not store this way."""

    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    token_id = _tokens(live_catalog, owner)["laptop"]["id"]

    response = live_catalog_client.delete(f"/devices/tokens/{token_id}", headers=_bearer(token))

    assert response.status_code == 204, response.text
    assert _tokens(live_catalog, owner)["laptop"]["is_valid"] is False


def test_signed_in_owner_still_manages_device_tokens(live_catalog, live_catalog_client):  # noqa: F811
    owner = _owner(live_catalog)
    live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    cookies = _cookies(live_catalog, owner)

    created = live_catalog_client.post("/devices/tokens", json={"device_id": "workstation"}, cookies=cookies)
    assert created.status_code == 201, created.text

    listed = live_catalog_client.get("/devices/tokens", cookies=cookies)
    assert listed.status_code == 200, listed.text
    assert {row["device_id"] for row in listed.json()["tokens"]} == {"laptop", "workstation"}

    code = live_catalog_client.post(
        "/devices/connect-codes",
        json={"device_id": "tablet", "code_challenge": "A" * 43},
        cookies=cookies,
    )
    assert code.status_code == 201, code.text

    revoked = live_catalog_client.post("/devices/machines/laptop/revoke", cookies=cookies)
    assert revoked.status_code == 200, revoked.text
    assert revoked.json()["revoked"] == 1


def test_device_token_still_reads_user_routes(live_catalog, live_catalog_client):  # noqa: F811
    """The web dev proxy and served-state QA read user routes with the device token."""

    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    seeded = live_catalog.commit_session(owner_id=owner, device_id="laptop")

    response = live_catalog_client.get("/timeline/sessions", headers=_bearer(token))

    assert response.status_code == 200, response.text
    assert str(seeded.session_id) in response.text


# ---------------------------------------------------------------------------
# The identity a device token resolves to names its machine
# ---------------------------------------------------------------------------


def test_catalog_device_token_resolves_to_a_device_bound_owner(live_catalog):  # noqa: F811
    owner = _owner(live_catalog)
    token = live_catalog.create_device_token(owner_id=owner, device_id="laptop")
    token_id = _tokens(live_catalog, owner)["laptop"]["id"]

    user = JWTAuthStrategy().validate_ws_token(token, None)

    assert isinstance(user, DeviceTokenUser)
    assert user.id == owner
    assert user.email == OWNER_EMAIL
    assert (user.device_id, user.device_token_id) == ("laptop", token_id)


def test_legacy_device_token_resolves_to_a_device_bound_owner(tmp_path):
    engine = make_engine(f"sqlite:///{tmp_path / 'legacy.db'}")
    Base.metadata.create_all(bind=engine)
    factory = make_sessionmaker(engine)
    plain = generate_device_token()
    with factory() as db:
        db.add(User(id=1, email="alice@example.com", role="ADMIN"))
        db.commit()
        row = DeviceToken(owner_id=1, device_id="laptop", token_hash=hash_token(plain))
        db.add(row)
        db.commit()
        token_id = str(row.id)

        user = JWTAuthStrategy().validate_ws_token(plain, db)

    assert isinstance(user, DeviceTokenUser)
    assert (user.id, user.email, user.role) == (1, "alice@example.com", "ADMIN")
    assert (user.device_id, user.device_token_id) == ("laptop", token_id)


# ---------------------------------------------------------------------------
# The shared check
# ---------------------------------------------------------------------------


def _device_user(device_id: str = "laptop") -> DeviceTokenUser:
    return DeviceTokenUser(id=1, email="alice@example.com", device_id=device_id, device_token_id="tok-1")


def _device_row(device_id: str = "laptop") -> DeviceToken:
    return DeviceToken(id=uuid4(), owner_id=1, device_id=device_id, token_hash="h")


@pytest.mark.parametrize(
    "principal",
    [
        _device_user(),
        Caller(owner_id=1, principal=_device_user()),
        _device_row(),
        Caller(owner_id=1, principal=_device_row()),
    ],
)
def test_device_principals_are_device_credentials(principal):
    credential = device_credential(principal)

    assert credential is not None
    assert credential.device_id == "laptop"
    with pytest.raises(HTTPException) as refused:
        refuse_device_credential(principal, action="list device tokens")
    assert refused.value.status_code == 403
    assert refused.value.detail["code"] == "device_token_not_allowed"


@pytest.mark.parametrize(
    "principal",
    [
        None,
        AuthenticatedUser(id=1, email="alice@example.com"),
        Caller(owner_id=1, principal=AuthenticatedUser(id=1, email="alice@example.com")),
        Caller(owner_id=1),
        ManagedSessionToken(owner_id=1, session_id=str(uuid4()), project=None, scope="coordination", device_id="laptop"),
    ],
)
def test_other_principals_are_not_device_credentials(principal):
    assert device_credential(principal) is None
    refuse_device_credential(principal, action="list device tokens")
    require_session_on_own_device(principal, SimpleNamespace(device_id="workstation"), action="answer prompts")


@pytest.mark.parametrize("principal", [_device_user(), _device_row()])
def test_device_credential_acts_only_on_its_own_machine(principal):
    require_session_on_own_device(principal, SimpleNamespace(device_id="laptop"), action="answer prompts")

    for session_device in ("workstation", "", None):
        with pytest.raises(HTTPException) as refused:
            require_session_on_own_device(principal, SimpleNamespace(device_id=session_device), action="answer prompts")
        assert refused.value.status_code == 403
        assert refused.value.detail["code"] == "session_on_another_device"
