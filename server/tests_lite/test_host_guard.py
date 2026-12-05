"""Auth-disabled servers answer only local Host names; the control socket refuses browsers."""

from __future__ import annotations

import os
from types import SimpleNamespace

import pytest
from cryptography.fernet import Fernet
from fastapi.testclient import TestClient
from starlette.applications import Starlette
from starlette.responses import PlainTextResponse
from starlette.routing import Route
from starlette.routing import WebSocketRoute
from starlette.websockets import WebSocketDisconnect

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

import zerg.dependencies.auth as auth_deps  # noqa: E402
from zerg.middleware.host_guard import HostGuardMiddleware  # noqa: E402
from zerg.middleware.host_guard import is_direct_loopback_request  # noqa: E402
from zerg.middleware.host_guard import is_rebinding_safe_host  # noqa: E402


@pytest.mark.parametrize(
    "host",
    ["localhost", "LOCALHOST:8080", "127.0.0.1", "127.0.0.1:47300", "192.168.1.20:8080", "[::1]", "[::1]:8080", None],
)
def test_local_and_ip_literal_hosts_are_safe(host):
    assert is_rebinding_safe_host(host) is True


@pytest.mark.parametrize(
    "host",
    ["evil.example", "evil.example:8080", "localhost.evil.example", "127.0.0.1.nip.io", "", ":8080", "localhost:", "[::1", "::1"],
)
def test_dns_names_and_malformed_hosts_are_not_safe(host):
    assert is_rebinding_safe_host(host) is False


async def _ok(_request):
    return PlainTextResponse("ok")


async def _ws(websocket):
    await websocket.accept()
    await websocket.send_text("hello")
    await websocket.close()


def _guarded(*, allow_any_host: bool = False) -> Starlette:
    app = Starlette(
        routes=[
            Route("/api/timeline/sessions", _ok),
            Route("/metrics", _ok),
            WebSocketRoute("/api/ws", _ws),
        ]
    )
    app.add_middleware(HostGuardMiddleware, allow_any_host=allow_any_host)
    return app


@pytest.fixture
def auth_disabled(monkeypatch):
    monkeypatch.setattr(auth_deps, "AUTH_DISABLED", True)


def test_rebound_host_is_rejected_while_auth_is_disabled(auth_disabled):
    client = TestClient(_guarded(), base_url="http://evil.example:8080")

    response = client.get("/api/timeline/sessions")

    assert response.status_code == 400
    assert response.json()["detail"].startswith("Invalid host header")


@pytest.mark.parametrize("base_url", ["http://localhost:8080", "http://127.0.0.1:8080", "http://[::1]:8080"])
def test_loopback_host_is_served_while_auth_is_disabled(auth_disabled, base_url):
    client = TestClient(_guarded(), base_url=base_url)

    assert client.get("/api/timeline/sessions").text == "ok"


def test_rebound_host_websocket_is_rejected_before_accept(auth_disabled):
    # websocket_connect ignores base_url; the Host header is set explicitly.
    client = TestClient(_guarded())

    with pytest.raises(WebSocketDisconnect) as exc:
        with client.websocket_connect("/api/ws", headers={"Host": "evil.example:8080"}):
            pass

    assert exc.value.code == 1008


def test_loopback_host_websocket_is_accepted(auth_disabled, monkeypatch):
    monkeypatch.setenv("TESTING", "0")
    client = TestClient(_guarded())

    with client.websocket_connect("/api/ws", headers={"Host": "127.0.0.1:8080"}) as socket:
        assert socket.receive_text() == "hello"


def test_any_host_is_served_when_auth_is_enabled(monkeypatch):
    monkeypatch.setattr(auth_deps, "AUTH_DISABLED", False)
    client = TestClient(_guarded(), base_url="https://tenant.example")

    assert client.get("/api/timeline/sessions").text == "ok"


def test_public_no_auth_opt_in_serves_any_host(auth_disabled):
    client = TestClient(_guarded(allow_any_host=True), base_url="https://demo.example")

    assert client.get("/api/timeline/sessions").text == "ok"


def test_metrics_keeps_its_own_gate(auth_disabled):
    client = TestClient(_guarded(), base_url="http://host.docker.internal:8080")

    assert client.get("/metrics").text == "ok"
    assert client.get("/api/timeline/sessions").status_code == 400


def test_test_client_host_needs_testing_mode(auth_disabled, monkeypatch):
    client = TestClient(_guarded())

    monkeypatch.setenv("TESTING", "1")
    assert client.get("/api/timeline/sessions").text == "ok"
    monkeypatch.setenv("TESTING", "0")
    assert client.get("/api/timeline/sessions").status_code == 400


def test_runtime_app_installs_the_guard(auth_disabled):
    from zerg.main import app

    client = TestClient(app, base_url="http://evil.example:8080")

    assert client.get("/").status_code == 400
    assert TestClient(app, base_url="http://localhost:8080").get("/").status_code != 400


def _request(client_host: str, headers: dict[str, str]) -> SimpleNamespace:
    return SimpleNamespace(client=SimpleNamespace(host=client_host), headers=headers)


def test_direct_loopback_request_needs_loopback_client_local_host_and_no_proxy_headers():
    assert is_direct_loopback_request(_request("127.0.0.1", {"host": "localhost:8080"})) is True
    assert is_direct_loopback_request(_request("::1", {})) is True
    assert is_direct_loopback_request(_request("203.0.113.7", {"host": "localhost:8080"})) is False
    assert is_direct_loopback_request(_request("127.0.0.1", {"host": "evil.example:8080"})) is False
    for header in ("x-forwarded-for", "forwarded", "x-real-ip"):
        assert is_direct_loopback_request(_request("127.0.0.1", {"host": "localhost", header: "203.0.113.7"})) is False


def test_health_does_not_trust_a_proxied_loopback_request(monkeypatch):
    from zerg.routers import health as health_mod

    monkeypatch.setattr(
        health_mod,
        "get_settings",
        lambda: SimpleNamespace(
            auth_disabled=False,
            public_site_url=None,
            app_public_url=None,
            public_api_url=None,
            internal_api_secret="x" * 32,
        ),
    )
    monkeypatch.setattr("zerg.dependencies.browser_auth._get_browser_session_user", lambda request: None)

    assert health_mod._request_is_trusted(_request("127.0.0.1", {"host": "localhost:8080"})) is True
    assert health_mod._request_is_trusted(_request("127.0.0.1", {"host": "localhost", "x-forwarded-for": "203.0.113.7"})) is False


def test_metrics_does_not_trust_a_rebound_loopback_request(monkeypatch):
    from zerg.routers import metrics as metrics_mod

    monkeypatch.delenv("LONGHOUSE_METRICS_TOKEN", raising=False)
    monkeypatch.setattr(
        metrics_mod,
        "get_settings",
        lambda: SimpleNamespace(
            auth_disabled=True,
            public_site_url=None,
            app_public_url=None,
            public_api_url=None,
            internal_api_secret="x" * 32,
        ),
    )

    assert metrics_mod._metrics_access_allowed(_request("127.0.0.1", {"host": "127.0.0.1:8080"})) is True
    assert metrics_mod._metrics_access_allowed(_request("127.0.0.1", {"host": "evil.example:8080"})) is False


# ---------------------------------------------------------------------------
# Machine control socket: Machine Agents are native and send no Origin.
# ---------------------------------------------------------------------------


def test_control_socket_rejects_a_browser_origin_before_accept(auth_disabled, monkeypatch):
    from zerg.main import app

    validated = []
    monkeypatch.setattr(
        "zerg.routers.agents_control._validate_websocket_device_token",
        lambda websocket: validated.append(websocket) or None,
    )
    client = TestClient(app, base_url="http://localhost:8080")

    with pytest.raises(WebSocketDisconnect) as exc:
        with client.websocket_connect("/api/agents/control/ws", headers={"Origin": "https://evil.example"}):
            pass

    assert exc.value.code == 1008
    assert validated == []


def test_control_socket_accepts_a_native_client_without_origin(auth_disabled, monkeypatch):
    from zerg.main import app

    monkeypatch.setattr(
        "zerg.routers.agents_control._validate_websocket_device_token",
        lambda websocket: SimpleNamespace(id=1, device_id="native-machine"),
    )
    client = TestClient(app, base_url="http://localhost:8080")

    with client.websocket_connect("/api/agents/control/ws"):
        pass
