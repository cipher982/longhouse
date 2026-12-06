"""APNs transport: direct to Apple (self-hosted) or via the control plane (hosted tenant).

A hosted tenant holds no APNs key; it asks the control plane to send, with its own
derived secret. docs/specs/hosted-tenant-secrets.md
"""

from __future__ import annotations

import json
import os
from datetime import datetime
from datetime import timezone
from types import SimpleNamespace
from unittest.mock import patch

import httpx
import pytest
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.config import _load_settings  # noqa: E402
from zerg.services import apns_sender  # noqa: E402
from zerg.services.apns_sender import APNSDeviceTarget  # noqa: E402
from zerg.services.apns_sender import LiveActivityPush  # noqa: E402
from zerg.services.apns_sender import SessionAttentionPush  # noqa: E402
from zerg.services.apns_sender import send_session_attention_push  # noqa: E402
from zerg.services.apns_sender import send_session_live_activity_push  # noqa: E402

TOKEN = "cd" * 32


def _p8() -> str:
    key = ec.generate_private_key(ec.SECP256R1())
    return key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()).decode()


def _settings(**overrides):
    base = dict(
        testing=False,
        apns_enabled=False,
        apns_team_id=None,
        apns_key_id=None,
        apns_private_key_p8=None,
        apns_topic="ai.longhouse.ios",
        control_plane_url=None,
        internal_api_secret="tenant-secret-value-123456",
    )
    base.update(overrides)
    ns = SimpleNamespace(**base)
    ns.push_enabled = bool(ns.apns_enabled or (ns.control_plane_url and os.getenv("INSTANCE_ID")))
    return ns


def _attention() -> SessionAttentionPush:
    return SessionAttentionPush(
        session_id="s1",
        state="blocked",
        occurred_at=datetime.now(timezone.utc),
        title="t",
        summary="s",
        project=None,
        provider="claude",
        tool_name=None,
        alert_title="Blocked",
        alert_body="needs you",
        collapse_id="lh-attn-s1",
        targets=(APNSDeviceTarget(device_token=TOKEN, push_environment="sandbox"),),
        time_sensitive=True,
    )


@pytest.fixture()
def wire():
    seen: list[httpx.Request] = []
    reply = {"response": lambda request: httpx.Response(200, json={"accepted": True, "apns_status": 200, "reason": None})}

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return reply["response"](request)

    real = httpx.AsyncClient
    with patch.object(apns_sender.httpx, "AsyncClient", lambda *a, **k: real(transport=httpx.MockTransport(handler))):
        yield seen, reply


@pytest.mark.asyncio
async def test_hosted_tenant_relays_through_control_plane_without_apns_key(wire, monkeypatch):
    seen, _ = wire
    monkeypatch.setenv("INSTANCE_ID", "acme")
    with patch.object(apns_sender, "get_settings", lambda: _settings(control_plane_url="https://control.example/")):
        assert await send_session_attention_push(_attention()) is True
    (request,) = seen
    assert str(request.url) == "https://control.example/api/tenant/acme/push/apns"
    assert request.headers["x-internal-token"] == "tenant-secret-value-123456"
    assert "authorization" not in request.headers
    body = json.loads(request.content)
    assert body["push_type"] == "alert"
    assert body["device_token"] == TOKEN
    assert body["environment"] == "sandbox"
    assert body["time_sensitive"] is True
    assert body["collapse_id"] == "lh-attn-s1"
    assert body["payload"]["aps"]["alert"]["title"] == "Blocked"


@pytest.mark.asyncio
async def test_relay_rejection_is_not_accepted(wire, monkeypatch):
    _, reply = wire
    reply["response"] = lambda request: httpx.Response(200, json={"accepted": False, "apns_status": 410, "reason": "Unregistered"})
    monkeypatch.setenv("INSTANCE_ID", "acme")
    with patch.object(apns_sender, "get_settings", lambda: _settings(control_plane_url="https://control.example")):
        assert await send_session_attention_push(_attention()) is False
    reply["response"] = lambda request: httpx.Response(429, json={"detail": {"code": "push_rate_limited"}})
    with patch.object(apns_sender, "get_settings", lambda: _settings(control_plane_url="https://control.example")):
        assert await send_session_attention_push(_attention()) is False


@pytest.mark.asyncio
async def test_live_activity_relays_with_its_push_type(wire, monkeypatch):
    seen, _ = wire
    monkeypatch.setenv("INSTANCE_ID", "acme")
    push = LiveActivityPush(
        registration_id="r",
        owner_id=1,
        session_id="s1",
        activity_id="a1",
        push_token=TOKEN,
        push_environment="production",
        state_hash="h",
        previous_state_hash=None,
        previous_push_at=None,
        occurred_at=datetime.now(timezone.utc),
        title="t",
        provider="claude",
        project=None,
        presence_state="running",
        display_phase="Running",
        active_tool=None,
        is_attention=False,
    )
    with patch.object(apns_sender, "get_settings", lambda: _settings(control_plane_url="https://control.example")):
        assert await send_session_live_activity_push(push) is True
    body = json.loads(seen[0].content)
    assert (body["push_type"], body["priority"], body["environment"]) == ("liveactivity", 5, "production")


@pytest.mark.asyncio
async def test_self_hosted_with_key_still_talks_to_apple_directly(wire, monkeypatch):
    seen, reply = wire
    reply["response"] = lambda request: httpx.Response(200)
    monkeypatch.setattr(apns_sender, "_cached_provider_token", None)
    monkeypatch.setattr(apns_sender, "_cached_provider_token_expires_at", None)
    direct = _settings(
        apns_enabled=True,
        apns_team_id="TEAM123456",
        apns_key_id="KEY1234567",
        apns_private_key_p8=_p8(),
        control_plane_url="https://control.example",
    )
    with patch.object(apns_sender, "get_settings", lambda: direct):
        assert await send_session_attention_push(_attention()) is True
    (request,) = seen
    assert str(request.url) == f"https://api.sandbox.push.apple.com/3/device/{TOKEN}"
    assert request.headers["apns-topic"] == "ai.longhouse.ios"
    assert request.headers["apns-interruption-level"] == "time-sensitive"


@pytest.mark.asyncio
async def test_no_credentials_and_no_control_plane_sends_nothing(wire):
    seen, _ = wire
    with patch.object(apns_sender, "get_settings", lambda: _settings()):
        assert await send_session_attention_push(_attention()) is False
    assert seen == []


def test_real_settings_hosted_tenant_has_push_without_apns_env(monkeypatch):
    for name in [name for name in os.environ if name.startswith("APNS_")]:
        monkeypatch.delenv(name)
    monkeypatch.setenv("CONTROL_PLANE_URL", "https://control.example")
    monkeypatch.setenv("INSTANCE_ID", "acme")
    monkeypatch.setenv("INTERNAL_API_SECRET", "x" * 32)
    settings = _load_settings()
    assert settings.apns_enabled is False
    assert settings.apns_relay_enabled is True
    assert settings.push_enabled is True
    monkeypatch.delenv("CONTROL_PLANE_URL")
    assert _load_settings().push_enabled is False
