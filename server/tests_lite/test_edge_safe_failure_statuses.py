"""Failures past the send path answer statuses that keep their JSON body at the edge.

Cloudflare replaces any origin 502 or 504 with its own HTML page. Interrupt,
question answers, provider sign-in, directed input and hosted sign-in all
answered one of the two, so their typed body reached the user as an edge
error page. Each now answers 424 when the failure is definite and 503 when the
outcome is unknown or the upstream could not answer, with a typed body
(``code`` and ``message``). The send path's version of this is
``test_send_path_across_deploys.py``; the static guard is
``test_no_edge_replaced_statuses.py``.
"""

from __future__ import annotations

from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace
from uuid import uuid4

import httpx
import pytest
from fastapi import HTTPException
from starlette.requests import Request
from starlette.responses import Response

# Statuses Cloudflare replaces with its own HTML page.
_EDGE_REPLACED = {502, 504}


def _assert_typed(exc: HTTPException, status_code: int, code: str) -> dict:
    assert exc.status_code == status_code
    assert exc.status_code not in _EDGE_REPLACED
    detail = exc.detail
    assert isinstance(detail, dict), detail
    assert detail["code"] == code
    return detail


@pytest.mark.asyncio
async def test_a_console_interrupt_the_machine_refused_is_a_typed_424(monkeypatch):
    from zerg.routers import session_chat

    async def refused(_db, *, owner_id, session_id):
        return SimpleNamespace(dispatched=False, error="engine refused the interrupt")

    monkeypatch.setattr(session_chat, "interrupt_console_turn", refused)

    with pytest.raises(HTTPException) as excinfo:
        await session_chat.interrupt_current_console_turn(uuid4(), db=None, current_user=SimpleNamespace(id=7))

    detail = _assert_typed(excinfo.value, 424, "interrupt_failed")
    assert detail["message"] == "engine refused the interrupt"


@pytest.mark.asyncio
async def test_a_question_answer_whose_outcome_is_unknown_is_a_typed_503(monkeypatch):
    from zerg.catalogd.client import CatalogUnavailable
    from zerg.routers import session_chat

    class SlowCatalog:
        async def call(self, *_args, **_kwargs):
            raise CatalogUnavailable("deadline expired", outcome_unknown=True)

    monkeypatch.setattr("zerg.services.catalogd_supervisor.get_catalogd_client", lambda: SlowCatalog())

    with pytest.raises(HTTPException) as excinfo:
        await session_chat._resolve_catalog_interaction(
            session_id=uuid4(),
            interaction_id="interaction-1",
            status_value="answered",
            response_payload={},
            response_text=None,
        )

    detail = _assert_typed(excinfo.value, 503, "pause_response_outcome_unknown")
    assert "may already have been recorded" in detail["message"]
    assert detail["retryable"] is False
    assert detail["refetch_required"] is True


@pytest.mark.asyncio
async def test_directed_input_whose_outcome_is_unknown_is_a_typed_503(monkeypatch):
    from zerg.catalogd.client import CatalogUnavailable
    from zerg.routers import agents_sessions

    class SlowCatalog:
        async def call(self, *_args, **_kwargs):
            raise CatalogUnavailable("deadline expired", outcome_unknown=True)

    monkeypatch.setattr(agents_sessions, "get_catalogd_client", lambda: SlowCatalog())

    with pytest.raises(HTTPException) as excinfo:
        await agents_sessions._directed_input_call("directed_input.create.v2", {})

    detail = _assert_typed(excinfo.value, 503, "directed_input_outcome_unknown")
    assert "may already have been delivered" in detail["message"]


@pytest.mark.asyncio
async def test_a_provider_sign_in_the_machine_never_answered_is_a_503(monkeypatch):
    from zerg.services import provider_sign_in

    class SilentMachine:
        def is_online(self, **_kwargs):
            return True

        async def send_command(self, **_kwargs):
            return SimpleNamespace(transport_ok=False, message=None, error="timed out")

    monkeypatch.setattr(provider_sign_in, "get_machine_control_channel_registry", lambda: SilentMachine())

    with pytest.raises(provider_sign_in.ProviderSignInError) as excinfo:
        await provider_sign_in.submit_provider_sign_in_code(owner_id=1, device_id="cinder", attempt_id="a", code="123")

    assert excinfo.value.status_code == 503
    assert excinfo.value.code == "machine_unreachable"


def _sso_settings():
    return SimpleNamespace(control_plane_url="https://control.example", internal_api_secret="secret")


def test_a_control_plane_502_during_sign_in_is_relayed_as_503(monkeypatch):
    from zerg.routers import auth_sso

    edge_page = httpx.Response(502, text="<!DOCTYPE html><title>Bad gateway</title>")
    monkeypatch.setattr(auth_sso.httpx, "post", lambda *_a, **_k: edge_page)

    with pytest.raises(HTTPException) as excinfo:
        auth_sso._exchange_handoff_code(
            control_plane_url="https://control.example",
            internal_api_secret="secret",
            code="one-use-code",
            tenant="david010",
        )

    assert excinfo.value.status_code == 503
    # The retry still treats it as the control plane being down.
    assert auth_sso._is_transient_handoff_error(excinfo.value)
    assert auth_sso._is_control_plane_outage(excinfo.value)


def test_a_malformed_control_plane_sign_in_reply_is_a_typed_503(monkeypatch):
    from zerg.routers import auth_sso

    monkeypatch.setattr(auth_sso.httpx, "post", lambda *_a, **_k: httpx.Response(200, text="not json"))

    with pytest.raises(HTTPException) as excinfo:
        auth_sso._exchange_handoff_code(
            control_plane_url="https://control.example",
            internal_api_secret="secret",
            code="one-use-code",
            tenant="david010",
        )

    _assert_typed(excinfo.value, 503, "cp_contract_invalid")
    # A contract fault is retried once but never read as an outage (no continuation).
    assert auth_sso._is_transient_handoff_error(excinfo.value)
    assert not auth_sso._is_control_plane_outage(excinfo.value)


@pytest.mark.asyncio
async def test_auth_refresh_with_a_malformed_control_plane_reply_is_a_typed_503_and_keeps_cookies(monkeypatch):
    from zerg.routers import auth_browser
    from zerg.routers import auth_sso

    settings = _sso_settings()
    monkeypatch.setattr(auth_browser, "get_settings", lambda: settings)
    monkeypatch.setattr(auth_sso, "hosted_instance_id", lambda: "david010")
    # A 200 whose refresh family is missing its expiry: the control plane answered, wrongly.
    malformed = httpx.Response(
        200,
        json={
            "runtime_token": "cp.runtime.jwt",
            "expires_in": 3600,
            "refresh_token": "lhr_next",
            "refresh_token_expires_at": (datetime.now(timezone.utc) - timedelta(minutes=1)).isoformat(),
        },
    )
    monkeypatch.setattr(auth_sso.httpx, "post", lambda *_a, **_k: malformed)
    request = Request(
        {
            "type": "http",
            "method": "POST",
            "path": "/api/auth/refresh",
            "headers": [(b"cookie", b"__Host-lh_refresh=lhr_old")],
            "query_string": b"",
        }
    )
    response = Response()

    with pytest.raises(HTTPException) as excinfo:
        await auth_browser.refresh_session(request, response)

    detail = _assert_typed(excinfo.value, 503, "cp_contract_invalid")
    assert detail["message"]
    assert response.headers.get("set-cookie") is None
