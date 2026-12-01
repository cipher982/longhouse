from __future__ import annotations

import os
from types import SimpleNamespace
from unittest.mock import MagicMock
from uuid import uuid4

import httpx
import pytest
import typer
from cryptography.fernet import Fernet
from fastapi import HTTPException
from starlette.requests import Request

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

from zerg.cli.sessions import _parse_retry_after
from zerg.cli.sessions import continue_session
from zerg.dependencies.agents_auth import _rate_buckets
from zerg.dependencies.agents_auth import _rate_lock
from zerg.dependencies.agents_auth import verify_agents_token
from zerg.models.device_token import DeviceToken


@pytest.fixture(autouse=True)
def _outside_managed_session(monkeypatch):
    """These tests send as the owner; an agent shell running them must not count."""

    monkeypatch.delenv("LONGHOUSE_MANAGED_SESSION_ID", raising=False)


def _req(method: str, path: str, token: str = "zdt_test_token") -> Request:
    return Request(
        {
            "type": "http",
            "method": method,
            "path": path,
            "headers": [(b"x-agents-token", token.encode())],
            "query_string": b"",
        }
    )


def test_control_lane_isolated_from_ingest_floods(monkeypatch):
    device_id = str(uuid4())
    fake_token = DeviceToken(id=device_id, owner_id=1, device_id="macbook", token_hash="h")

    monkeypatch.setattr(
        "zerg.dependencies.agents_auth._validate_device_token_for_request",
        lambda token: fake_token,
    )
    monkeypatch.setattr(
        "zerg.dependencies.agents_auth.get_settings",
        lambda: SimpleNamespace(auth_disabled=False, testing=False, single_tenant=True),
    )
    monkeypatch.setattr("zerg.dependencies.agents_auth._RATE_LIMIT_MAX_REQUESTS", 2)
    monkeypatch.setattr("zerg.dependencies.agents_auth._RATE_LIMIT_WINDOW_SECONDS", 60.0)

    with _rate_lock:
        _rate_buckets.clear()

    # Saturate the ingest bucket (limit = 2)
    req_ingest1 = _req("POST", "/api/agents/presence")
    verify_agents_token(req_ingest1)
    assert req_ingest1.state.agents_rate_key == f"device:{device_id}:ingest"

    req_ingest2 = _req("POST", "/api/agents/presence")
    verify_agents_token(req_ingest2)

    # 3rd ingest request is 429 rate-limited
    req_ingest3 = _req("POST", "/api/agents/presence")
    with pytest.raises(HTTPException) as exc_info:
        verify_agents_token(req_ingest3)
    assert exc_info.value.status_code == 429

    # Control request (send-live) uses its own bucket and SUCCEEDS despite saturated ingest
    req_control = _req("POST", f"/api/agents/sessions/{uuid4()}/send-live")
    resolved_control = verify_agents_token(req_control)
    assert resolved_control is fake_token
    assert req_control.state.agents_rate_key == f"device:{device_id}:control"

    # Read request (tail) also uses its own bucket and SUCCEEDS
    req_read = _req("GET", f"/api/agents/sessions/{uuid4()}/tail")
    resolved_read = verify_agents_token(req_read)
    assert resolved_read is fake_token
    assert req_read.state.agents_rate_key == f"device:{device_id}:read"


def test_history_import_writes_do_not_consume_the_ingest_bucket(monkeypatch):
    """A first import is thousands of storage-v2 writes; request counting must not
    pace it, and it must not starve the machine's live runtime events."""
    device_id = str(uuid4())
    fake_token = DeviceToken(id=device_id, owner_id=1, device_id="macbook", token_hash="h")
    monkeypatch.setattr(
        "zerg.dependencies.agents_auth._validate_device_token_for_request",
        lambda token: fake_token,
    )
    monkeypatch.setattr(
        "zerg.dependencies.agents_auth.get_settings",
        lambda: SimpleNamespace(auth_disabled=False, testing=False, single_tenant=True),
    )
    monkeypatch.setattr("zerg.dependencies.agents_auth._RATE_LIMIT_MAX_REQUESTS", 2)
    monkeypatch.setattr("zerg.dependencies.agents_auth._RATE_LIMIT_WINDOW_SECONDS", 60.0)
    with _rate_lock:
        _rate_buckets.clear()

    for path, method in [
        ("/api/agents/storage/v2/envelopes", "POST"),
        ("/api/agents/storage/v2/media/claims", "POST"),
        ("/api/agents/storage/v2/media/" + "b" * 64, "PUT"),
    ] * 10:
        request = _req(method, path)
        assert verify_agents_token(request) is fake_token
        assert request.state.agents_rate_key == f"device:{device_id}:storage"

    with _rate_lock:
        assert f"device:{device_id}:storage" not in _rate_buckets
    for _ in range(2):
        verify_agents_token(_req("POST", "/api/agents/presence"))
    with pytest.raises(HTTPException) as exc_info:
        verify_agents_token(_req("POST", "/api/agents/presence"))
    assert exc_info.value.status_code == 429


def test_parse_retry_after():
    resp_no_header = httpx.Response(429)
    assert _parse_retry_after(resp_no_header, default=2.0) == 2.0

    resp_valid = httpx.Response(429, headers={"Retry-After": "3"})
    assert _parse_retry_after(resp_valid) == 3.0

    resp_float = httpx.Response(429, headers={"Retry-After": "1.5"})
    assert _parse_retry_after(resp_float) == 1.5

    # Clamped to min 0.5s and max 5.0s
    resp_too_low = httpx.Response(429, headers={"Retry-After": "0.1"})
    assert _parse_retry_after(resp_too_low) == 0.5

    resp_too_high = httpx.Response(429, headers={"Retry-After": "120"})
    assert _parse_retry_after(resp_too_high) == 5.0

    resp_invalid = httpx.Response(429, headers={"Retry-After": "invalid"})
    assert _parse_retry_after(resp_invalid, default=1.0) == 1.0


def test_continue_session_retries_on_429(monkeypatch, capsys):
    session_id = str(uuid4())
    monkeypatch.setattr("zerg.cli.sessions._load_api_credentials", lambda **kwargs: ("http://test", "zdt_tok"))

    attempts = 0

    def mock_post(url, headers=None, json=None):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            return httpx.Response(
                429,
                headers={"Retry-After": "1"},
                content=b'{"detail":"Rate limit exceeded for agents API token."}',
                request=httpx.Request("POST", url),
            )
        return httpx.Response(
            200,
            headers={"Content-Type": "application/json"},
            content=b'{"outcome":"queued","live_input_id":"live-1","intent":"auto","client_request_id":"req-1"}',
            request=httpx.Request("POST", url),
        )

    client_mock = MagicMock()
    client_mock.__enter__.return_value = client_mock
    client_mock.post = mock_post

    monkeypatch.setattr(httpx, "Client", lambda **kwargs: client_mock)
    monkeypatch.setattr("time.sleep", lambda s: None)

    # Should succeed after 1 retry without raising SystemExit/typer.Exit
    continue_session(
        session_id=session_id,
        message="hello peer",
        steer=False,
        follow_up=False,
        output_json=False,
        client_request_id=None,
        current_session_id=None,
        url=None,
        token=None,
        claude_dir=None,
    )

    printed = capsys.readouterr().out
    assert attempts == 2
    # The point of the rewrite: the sender is told where the message is, not
    # merely that a transport accepted it.
    assert "Waiting to start" in printed
    assert "live-1" in printed
    assert "running turn ends" in printed
    assert "expires after 30 minutes" in printed
    assert "Accepted" not in printed


def test_continue_session_reports_its_key_for_an_ambiguous_api_failure(monkeypatch, capsys):
    """502/503 means the input may be committed; the key resolves it."""

    session_id = str(uuid4())
    monkeypatch.setattr("zerg.cli.sessions._load_api_credentials", lambda **kwargs: ("http://test", "zdt_tok"))

    def mock_post(url, headers=None, json=None):
        return httpx.Response(
            502,
            headers={"Content-Type": "application/json"},
            content=b'{"detail":{"error_code":"delivery_unknown","message":"provider outcome is unknown"}}',
            request=httpx.Request("POST", url),
        )

    client_mock = MagicMock()
    client_mock.__enter__.return_value = client_mock
    client_mock.post = mock_post

    monkeypatch.setattr(httpx, "Client", lambda **kwargs: client_mock)

    with pytest.raises(typer.Exit) as excinfo:
        continue_session(
            session_id=session_id,
            message="maybe delivered",
            steer=False,
            follow_up=False,
            output_json=False,
            client_request_id="stable-key-2",
            current_session_id=None,
            url=None,
            token=None,
            claude_dir=None,
        )

    assert excinfo.value.exit_code == 1
    printed = capsys.readouterr().out
    assert "Delivery not confirmed" in printed
    assert "stable-key-2" in printed
    assert "--client-request-id" in printed


def test_continue_session_reports_its_idempotency_key_on_timeout(monkeypatch, capsys):
    """A timed-out send may have been accepted; the key makes retrying a resolve."""

    session_id = str(uuid4())
    monkeypatch.setattr("zerg.cli.sessions._load_api_credentials", lambda **kwargs: ("http://test", "zdt_tok"))

    def mock_post(url, headers=None, json=None):
        raise httpx.TimeoutException("read timed out")

    client_mock = MagicMock()
    client_mock.__enter__.return_value = client_mock
    client_mock.post = mock_post

    monkeypatch.setattr(httpx, "Client", lambda **kwargs: client_mock)

    with pytest.raises(typer.Exit) as excinfo:
        continue_session(
            session_id=session_id,
            message="maybe delivered",
            steer=False,
            follow_up=False,
            output_json=False,
            client_request_id="stable-key-1",
            current_session_id=None,
            url=None,
            token=None,
            claude_dir=None,
        )

    assert excinfo.value.exit_code == 1
    printed = capsys.readouterr().out
    assert "timed out" in printed
    assert "stable-key-1" in printed
    assert "--client-request-id" in printed


def test_continue_session_does_not_call_an_unresolved_steer_delivered(monkeypatch, capsys):
    """A replay of an in-flight steer reports unknown, not steered."""

    session_id = str(uuid4())
    monkeypatch.setattr("zerg.cli.sessions._load_api_credentials", lambda **kwargs: ("http://test", "zdt_tok"))

    def mock_post(url, headers=None, json=None):
        return httpx.Response(
            200,
            headers={"Content-Type": "application/json"},
            content=b'{"outcome":"unknown","live_input_id":"live-9","intent":"steer","client_request_id":"req-9"}',
            request=httpx.Request("POST", url),
        )

    client_mock = MagicMock()
    client_mock.__enter__.return_value = client_mock
    client_mock.post = mock_post

    monkeypatch.setattr(httpx, "Client", lambda **kwargs: client_mock)

    continue_session(
        session_id=session_id,
        message="redirect hot",
        steer=True,
        follow_up=False,
        output_json=False,
        client_request_id=None,
        current_session_id=None,
        url=None,
        token=None,
        claude_dir=None,
    )

    printed = capsys.readouterr().out
    assert "outcome unknown" in printed
    assert "Steered into" not in printed


def test_continue_session_explains_a_refused_steer(monkeypatch, capsys):
    session_id = str(uuid4())
    monkeypatch.setattr("zerg.cli.sessions._load_api_credentials", lambda **kwargs: ("http://test", "zdt_tok"))

    def mock_post(url, headers=None, json=None):
        assert json["intent"] == "steer"
        return httpx.Response(
            409,
            headers={"Content-Type": "application/json"},
            content=b'{"detail":{"error_code":"steer_requires_active_turn","message":"This session has no active turn to steer; nothing was sent.","retry_with_intent":"follow_up"}}',
            request=httpx.Request("POST", url),
        )

    client_mock = MagicMock()
    client_mock.__enter__.return_value = client_mock
    client_mock.post = mock_post

    monkeypatch.setattr(httpx, "Client", lambda **kwargs: client_mock)

    with pytest.raises(typer.Exit) as excinfo:
        continue_session(
            session_id=session_id,
            message="redirect hot",
            steer=True,
            follow_up=False,
            output_json=False,
            client_request_id=None,
            current_session_id=None,
            url=None,
            token=None,
            claude_dir=None,
        )

    assert excinfo.value.exit_code == 1
    printed = capsys.readouterr().out
    assert "Not sent" in printed
    assert "without --steer" in printed


def test_interrupt_retries_on_429(monkeypatch):
    session_id = str(uuid4())
    monkeypatch.setattr("zerg.cli.sessions._load_api_credentials", lambda **kwargs: ("http://test", "zdt_tok"))

    attempts = 0

    def mock_post(url, headers=None):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            return httpx.Response(
                429,
                headers={"Retry-After": "1"},
                content=b'{"detail":"Rate limit exceeded for agents API token."}',
                request=httpx.Request("POST", url),
            )
        return httpx.Response(
            200,
            headers={"Content-Type": "application/json"},
            content=b'{"interrupt_dispatched":true,"session_id":"test-session"}',
            request=httpx.Request("POST", url),
        )

    client_mock = MagicMock()
    client_mock.__enter__.return_value = client_mock
    client_mock.post = mock_post

    monkeypatch.setattr(httpx, "Client", lambda **kwargs: client_mock)
    monkeypatch.setattr("time.sleep", lambda s: None)

    from zerg.cli.sessions import interrupt

    interrupt(
        session_id=session_id,
        current_session_id=None,
        url=None,
        token=None,
        claude_dir=None,
    )
    assert attempts == 2


def test_continue_session_refuses_to_speak_for_the_owner_from_an_agent_shell(monkeypatch, capsys):
    """An agent's shell carries its managed session id; `continue` would send as the owner."""

    current = str(uuid4())
    target = str(uuid4())
    monkeypatch.setenv("LONGHOUSE_MANAGED_SESSION_ID", current)
    monkeypatch.setattr(
        "zerg.cli.sessions._load_api_credentials",
        lambda **kwargs: pytest.fail("credentials must not be loaded for a refused send"),
    )
    kwargs = dict(
        session_id=target,
        message="hello peer",
        steer=False,
        follow_up=False,
        output_json=False,
        client_request_id=None,
        current_session_id=None,
        url=None,
        token=None,
        claude_dir=None,
    )

    with pytest.raises(typer.Exit) as refused:
        continue_session(**kwargs, as_owner=False)
    assert refused.value.exit_code == 2
    err = capsys.readouterr().err
    assert current in err and "`send` tool" in err

    monkeypatch.setattr(
        "zerg.cli.sessions._load_api_credentials",
        lambda **kwargs: (_ for _ in ()).throw(RuntimeError("reached the send")),
    )
    with pytest.raises(RuntimeError, match="reached the send"):
        continue_session(**kwargs, as_owner=True)


def test_continue_session_reports_what_the_server_applied_not_the_flag(monkeypatch, capsys):
    """`--steer "/compact"` becomes a follow-up on the server (a command never enters a running turn)."""

    session_id = str(uuid4())
    monkeypatch.setattr("zerg.cli.sessions._load_api_credentials", lambda **kwargs: ("http://test", "zdt_tok"))

    def mock_post(url, headers=None, json=None):
        return httpx.Response(
            200,
            headers={"Content-Type": "application/json"},
            content=b'{"outcome":"queued","live_input_id":"live-7","intent":"follow_up","client_request_id":"req-7"}',
            request=httpx.Request("POST", url),
        )

    client_mock = MagicMock()
    client_mock.__enter__.return_value = client_mock
    client_mock.post = mock_post
    monkeypatch.setattr(httpx, "Client", lambda **kwargs: client_mock)

    continue_session(
        session_id=session_id,
        message="/compact",
        steer=True,
        follow_up=False,
        output_json=False,
        client_request_id=None,
        current_session_id=None,
        url=None,
        token=None,
        claude_dir=None,
    )

    printed = capsys.readouterr().out
    assert "Steered" not in printed
    assert "Waiting to start" in printed
