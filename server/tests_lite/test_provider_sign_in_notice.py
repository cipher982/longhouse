"""Session detail warns before a send when the machine reports its provider signed out."""

from __future__ import annotations

import os
from types import SimpleNamespace

from cryptography.fernet import Fernet

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

from zerg.services.input_failure_copy import provider_sign_in_notice  # noqa: E402
from zerg.services.session_views import SessionResponse  # noqa: E402


class _Registry:
    def __init__(self, infos):
        self.infos = infos

    def info(self, *, owner_id, device_id):
        return self.infos.get((owner_id, device_id))


def _detail(**fields):
    return SessionResponse.model_construct(id="s1", provider="codex", device_id="cube-ws", provider_sign_in_notice=None, **fields)


def _attach(monkeypatch, infos, result):
    from zerg.routers import agents_sessions

    monkeypatch.setattr(agents_sessions, "get_machine_control_channel_registry", lambda: _Registry(infos))
    return agents_sessions._with_provider_sign_in_notice(result, owner_id=1)


def _info(readiness, machine_name="cube-ws"):
    return SimpleNamespace(machine_name=machine_name, provider_readiness=readiness)


def test_signed_out_and_refused_providers_get_a_notice():
    for state in ("not_authenticated", "auth_failed"):
        assert (
            provider_sign_in_notice({"state": state}, provider="codex", machine_name="cube-ws")
            == "Codex on cube-ws needs you to sign in again. Sign in there, or messages will not reach Codex."
        )


def test_a_failed_credential_helper_says_so():
    notice = provider_sign_in_notice(
        {"state": "auth_failed", "auth_failure_reason": "provider_auth_helper_failed"}, provider="claude", machine_name="cinder"
    )
    assert notice == "Claude's credential helper failed on cinder. Fix it there, or messages will not reach Claude."


def test_ready_unknown_missing_or_unreported_readiness_is_silent():
    for readiness in ({"state": "ready"}, {"state": "unknown"}, {"state": "cli_missing"}, {}, None):
        assert provider_sign_in_notice(readiness, provider="codex", machine_name="cube-ws") is None


def test_session_detail_carries_the_notice_without_changing_the_cached_result(monkeypatch):
    original = _detail()
    served = _attach(monkeypatch, {(1, "cube-ws"): _info({"codex": {"state": "not_authenticated"}})}, original)

    assert served.provider_sign_in_notice == (
        "Codex on cube-ws needs you to sign in again. Sign in there, or messages will not reach Codex."
    )
    assert original.provider_sign_in_notice is None


def test_session_detail_is_untouched_when_the_machine_is_fine_offline_or_unknown(monkeypatch):
    ready = {(1, "cube-ws"): _info({"codex": {"state": "ready"}})}
    other_provider = {(1, "cube-ws"): _info({"claude": {"state": "not_authenticated"}})}
    for infos in (ready, other_provider, {}):
        original = _detail()
        assert _attach(monkeypatch, infos, original) is original
    no_device = SessionResponse.model_construct(id="s1", provider="codex", device_id=None, provider_sign_in_notice=None)
    assert _attach(monkeypatch, {}, no_device) is no_device


def test_machine_name_falls_back_to_the_device_id(monkeypatch):
    served = _attach(monkeypatch, {(1, "cube-ws"): _info({"codex": {"state": "auth_failed"}}, machine_name=None)}, _detail())
    assert served.provider_sign_in_notice.startswith("Codex on cube-ws needs you")
