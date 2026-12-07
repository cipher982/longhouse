"""Web hardening: body size cap, HSTS, browser rate limits, websocket topic audience,
and directed-input target boundary."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace
from uuid import UUID

import pytest
from fastapi import Depends
from fastapi import FastAPI
from fastapi import HTTPException
from fastapi import Request
from starlette.applications import Starlette
from starlette.responses import JSONResponse
from starlette.routing import Route
from starlette.testclient import TestClient

from zerg.dependencies import rate_limit as rl
from zerg.middleware.body_size_limit import _MIB
from zerg.middleware.body_size_limit import DEFAULT_LIMIT_BYTES
from zerg.middleware.body_size_limit import BodySizeLimitMiddleware
from zerg.middleware.body_size_limit import limit_for
from zerg.middleware.security_headers import SecurityHeadersMiddleware

# ---------------------------------------------------------------------------
# Body size cap
# ---------------------------------------------------------------------------


def _echo_app() -> Starlette:
    async def echo(request: Request):
        body = await request.body()
        return JSONResponse({"size": len(body)})

    async def swallow(request: Request):
        # A handler that catches everything, like several real routes do.
        try:
            body = await request.body()
        except Exception:  # noqa: BLE001
            return JSONResponse({"error": "handler saw a failure"}, status_code=500)
        return JSONResponse({"size": len(body)})

    app = Starlette(
        routes=[
            Route("/api/thing", echo, methods=["POST"]),
            Route("/api/swallow", swallow, methods=["POST"]),
            Route("/api/agents/heartbeat", echo, methods=["POST"]),
            Route("/api/agents/storage/v2/envelopes", echo, methods=["POST"]),
        ]
    )
    app.add_middleware(BodySizeLimitMiddleware)
    return app


def test_default_limit_rejects_declared_oversize_body_with_413():
    client = TestClient(_echo_app())
    response = client.post("/api/thing", content=b"x" * (DEFAULT_LIMIT_BYTES + 1))
    assert response.status_code == 413
    assert response.json()["detail"]["code"] == "request_too_large"


def test_default_limit_allows_body_at_the_limit():
    client = TestClient(_echo_app())
    response = client.post("/api/thing", content=b"x" * DEFAULT_LIMIT_BYTES)
    assert response.status_code == 200
    assert response.json() == {"size": DEFAULT_LIMIT_BYTES}


def test_chunked_body_without_content_length_is_cut_off_mid_stream():
    client = TestClient(_echo_app())

    def chunks():
        for _ in range(DEFAULT_LIMIT_BYTES // (256 * 1024) + 4):
            yield b"y" * (256 * 1024)

    response = client.post("/api/thing", content=chunks())
    assert response.status_code == 413


def test_handler_that_swallows_the_read_failure_still_answers_413():
    client = TestClient(_echo_app())

    def chunks():
        for _ in range(DEFAULT_LIMIT_BYTES // (256 * 1024) + 4):
            yield b"y" * (256 * 1024)

    response = client.post("/api/swallow", content=chunks())
    assert response.status_code == 413


def test_ingest_routes_keep_their_larger_limits():
    client = TestClient(_echo_app())
    # 5 MiB is over the default but well inside heartbeat and envelope limits.
    big = b"z" * (5 * _MIB)
    assert client.post("/api/thing", content=big).status_code == 413
    assert client.post("/api/agents/heartbeat", content=big).status_code == 200
    assert client.post("/api/agents/storage/v2/envelopes", content=big).status_code == 200
    over_heartbeat = b"z" * (10 * _MIB + 1)
    assert client.post("/api/agents/heartbeat", content=over_heartbeat).status_code == 413


def test_limits_sit_above_the_largest_body_each_route_accepts():
    from zerg.routers.agents_storage_v2 import MAX_WIRE_BODY_BYTES
    from zerg.routers.heartbeat import MAX_HEARTBEAT_DECODED_BYTES
    from zerg.routers.runtime import _MAX_BATCH_BYTES
    from zerg.services.bug_reports import MAX_REPORT_FILE_BYTES
    from zerg.services.bug_reports import MAX_REPORT_FILES
    from zerg.services.media_store import MAX_MEDIA_BYTES as LEGACY_MEDIA
    from zerg.services.session_input_attachments import MAX_ATTACHMENT_BYTES
    from zerg.services.session_input_attachments import MAX_ATTACHMENTS_PER_INPUT
    from zerg.storage_v2.media_objects import MAX_MEDIA_BYTES

    assert limit_for("/api/agents/storage/v2/envelopes") > MAX_WIRE_BODY_BYTES
    assert limit_for("/api/agents/storage/v2/media/abc") > MAX_MEDIA_BYTES
    assert limit_for("/api/agents/media/abc") > LEGACY_MEDIA
    assert limit_for("/api/agents/runtime/events/batch") > _MAX_BATCH_BYTES
    assert limit_for("/api/agents/heartbeat") > MAX_HEARTBEAT_DECODED_BYTES
    assert limit_for("/api/sessions/x/inputs-multipart/") == limit_for("/api/sessions/x/inputs-multipart")
    assert limit_for("/api/reports") > MAX_REPORT_FILES * MAX_REPORT_FILE_BYTES
    assert limit_for("/api/agents/reports") > MAX_REPORT_FILES * MAX_REPORT_FILE_BYTES
    assert limit_for("/api/sessions/x/inputs-multipart") > MAX_ATTACHMENTS_PER_INPUT * MAX_ATTACHMENT_BYTES
    assert limit_for("/api/agents/sessions/x/inputs-multipart") > MAX_ATTACHMENTS_PER_INPUT * MAX_ATTACHMENT_BYTES


def test_session_input_json_fits_the_default_limit():
    from zerg.routers.session_chat import SESSION_INPUT_MAX_UTF8_BYTES

    # Worst case: every byte a control character, escaped to 6 bytes of JSON.
    assert DEFAULT_LIMIT_BYTES > 6 * SESSION_INPUT_MAX_UTF8_BYTES


# ---------------------------------------------------------------------------
# HSTS
# ---------------------------------------------------------------------------


def _headers_for(*, scheme: str) -> dict[str, str]:
    async def ok(request: Request):
        return JSONResponse({})

    app = Starlette(routes=[Route("/x", ok)])
    app.add_middleware(SecurityHeadersMiddleware)
    client = TestClient(app, base_url=f"{scheme}://testserver")
    return {k.lower(): v for k, v in client.get("/x").headers.items()}


def test_hsts_is_sent_over_https(monkeypatch):
    monkeypatch.delenv("CONTROL_PLANE_URL", raising=False)
    monkeypatch.delenv("LONGHOUSE_COOKIE_SECURE", raising=False)
    assert "max-age=31536000" in _headers_for(scheme="https")["strict-transport-security"]


def test_hsts_is_not_sent_over_plain_http_on_a_self_hosted_server(monkeypatch):
    monkeypatch.delenv("CONTROL_PLANE_URL", raising=False)
    monkeypatch.delenv("LONGHOUSE_COOKIE_SECURE", raising=False)
    assert "strict-transport-security" not in _headers_for(scheme="http")


def test_hsts_is_sent_on_a_hosted_tenant_behind_a_proxy_that_reports_http(monkeypatch):
    monkeypatch.setenv("CONTROL_PLANE_URL", "https://control.example.test")
    assert "strict-transport-security" in _headers_for(scheme="http")


# ---------------------------------------------------------------------------
# Rate limits
# ---------------------------------------------------------------------------


@pytest.fixture(autouse=True)
def _fresh_buckets(monkeypatch):
    # The test settings disable sign-in, which turns limits off; these tests run a signed-in server.
    monkeypatch.setattr(rl, "get_settings", lambda: SimpleNamespace(auth_disabled=False))
    rl.reset_rate_limits()
    yield
    rl.reset_rate_limits()


def test_a_server_without_sign_in_applies_no_limits(monkeypatch):
    monkeypatch.setattr(rl, "get_settings", lambda: SimpleNamespace(auth_disabled=True))
    for _ in range(5):
        assert rl.check_rate_limit("open:acct:1", limit=1, window_seconds=60) is None


def test_check_rate_limit_counts_a_sliding_window(monkeypatch):
    now = [100.0]
    monkeypatch.setattr(rl.time, "monotonic", lambda: now[0])
    assert rl.check_rate_limit("k", limit=2, window_seconds=10) is None
    assert rl.check_rate_limit("k", limit=2, window_seconds=10) is None
    retry = rl.check_rate_limit("k", limit=2, window_seconds=10)
    assert retry is not None and 1 <= retry <= 10
    assert rl.check_rate_limit("other", limit=2, window_seconds=10) is None
    now[0] += 11
    assert rl.check_rate_limit("k", limit=2, window_seconds=10) is None


def test_bucket_table_is_bounded(monkeypatch):
    monkeypatch.setattr(rl, "_MAX_KEYS", 8)
    for index in range(50):
        rl.check_rate_limit(f"k{index}", limit=1, window_seconds=60)
    assert len(rl._CLIENT_BUCKETS) <= 8


def test_a_flood_of_client_keys_cannot_evict_an_account_bucket(monkeypatch):
    monkeypatch.setattr(rl, "_MAX_KEYS", 8)
    assert rl.check_rate_limit("x:acct:1", limit=1, window_seconds=60) is None
    for index in range(50):
        rl.check_rate_limit(f"x:ip:{index}", limit=1, window_seconds=60)
    assert rl.check_rate_limit("x:acct:1", limit=1, window_seconds=60) is not None


def test_cookie_limit_is_keyed_on_the_callers_own_cookie():
    app = FastAPI()

    @app.post("/r", dependencies=[Depends(rl.limit_per_cookie("t-ck", cookie_names=("rt",), limit=1, window_seconds=60))])
    def route():
        return {}

    owner = TestClient(app, cookies={"rt": "owner-token"})
    stranger = TestClient(app)
    assert owner.post("/r").status_code == 200
    # A stranger hammering the route (cookie-less or with a made-up cookie) cannot spend the owner's allowance.
    assert stranger.post("/r").status_code == 200
    assert stranger.post("/r").status_code == 429
    stranger.cookies.set("rt", "other")
    assert stranger.post("/r").status_code == 200
    assert owner.post("/r").status_code == 429


def _limited_app() -> FastAPI:
    app = FastAPI()
    current = {"owner": 1}

    def fake_caller():
        return SimpleNamespace(owner_id=current["owner"])

    @app.post("/ip", dependencies=[Depends(rl.limit_per_ip("t-ip", limit=2, window_seconds=60))])
    def by_ip():
        return {}

    @app.post("/acct", dependencies=[Depends(rl.limit_per_account("t-acct", limit=2, window_seconds=60, caller_dependency=fake_caller))])
    def by_account():
        return {}

    @app.post("/set-owner/{owner}")
    def set_owner(owner: int):
        current["owner"] = owner
        return {}

    return app


def test_per_ip_limit_returns_429_with_retry_after():
    client = TestClient(_limited_app())
    assert client.post("/ip").status_code == 200
    assert client.post("/ip").status_code == 200
    blocked = client.post("/ip")
    assert blocked.status_code == 429
    assert int(blocked.headers["retry-after"]) >= 1
    assert blocked.json()["detail"]["code"] == "rate_limited"


def test_per_account_limit_is_separate_per_account():
    client = TestClient(_limited_app())
    assert client.post("/acct").status_code == 200
    assert client.post("/acct").status_code == 200
    assert client.post("/acct").status_code == 429
    client.post("/set-owner/2")
    assert client.post("/acct").status_code == 200


def test_unauthenticated_request_cannot_fill_an_account_bucket():
    app = FastAPI()

    def refuse():
        raise HTTPException(status_code=401, detail="no")

    @app.post("/acct", dependencies=[Depends(rl.limit_per_account("t-401", limit=1, window_seconds=60, caller_dependency=refuse))])
    def route():
        return {}

    client = TestClient(app)
    for _ in range(5):
        assert client.post("/acct").status_code == 401
    assert not rl._ACCOUNT_BUCKETS and not rl._CLIENT_BUCKETS


def _route_has_limit(route, bucket: str) -> bool:
    for dep in route.dependant.dependencies:
        call = dep.call
        if getattr(call, "__module__", None) == rl.__name__ and bucket in {
            cell.cell_contents for cell in (call.__closure__ or ()) if isinstance(cell.cell_contents, str)
        }:
            return True
    return False


@pytest.mark.parametrize(
    ("module", "method", "path", "bucket"),
    [
        ("auth_browser", "POST", "/auth/google", "auth-google"),
        ("auth_browser", "POST", "/auth/refresh", "auth-refresh"),
        ("device_tokens", "POST", "/devices/tokens", "device-token-mint"),
        ("device_tokens", "POST", "/devices/connect-codes", "connect-code"),
        ("user_data", "POST", "/user-data/exports", "export-start"),
        ("user_data", "GET", "/user-data/exports/{export_id}/download", "export-download"),
        ("user_data", "DELETE", "/user-data/account", "account-delete"),
        ("user_data", "DELETE", "/user-data/sessions/{session_id}", "session-delete"),
        ("timeline", "GET", "/timeline/sessions/semantic", "browser-search"),
        ("timeline", "GET", "/timeline/recall", "browser-search"),
        ("timeline", "GET", "/timeline/recall/context", "browser-search"),
        ("timeline", "GET", "/timeline/sessions/{session_id}/export", "session-export"),
    ],
)
def test_abuse_prone_browser_routes_are_rate_limited(module, method, path, bucket):
    import importlib

    from fastapi.routing import iter_route_contexts

    router = importlib.import_module(f"zerg.routers.{module}").router
    matches = [
        ctx.original_route
        for ctx in iter_route_contexts(router.routes)
        if ctx.path == path and method in getattr(ctx.original_route, "methods", ())
    ]
    assert matches, f"route {method} {path} not found on {module}"
    assert any(_route_has_limit(route, bucket) for route in matches), f"{method} {path} has no {bucket} limit"


# ---------------------------------------------------------------------------
# WebSocket topic audience
# ---------------------------------------------------------------------------


class _FakeSocket:
    def __init__(self):
        self.sent: list[dict] = []

    async def send_json(self, message):
        self.sent.append(message)

    async def close(self, code: int = 1000):
        pass


def _run_user_subscription(*, authenticated_as: int, topic_user_id: int, principal_id: int | None) -> list[dict]:
    from zerg.websocket.handlers import handle_user_subscription
    from zerg.websocket.manager import topic_manager

    async def scenario() -> list[dict]:
        socket = _FakeSocket()
        principal = (
            SimpleNamespace(id=principal_id, email="me@example.test", display_name="Me", avatar_url=None)
            if principal_id is not None
            else None
        )
        await topic_manager.connect("c-test", socket, authenticated_as, principal=principal)
        try:
            await handle_user_subscription("c-test", topic_user_id, "m1", None)
            await asyncio.sleep(0.05)  # let the writer task flush the queue
            return list(socket.sent)
        finally:
            await topic_manager.disconnect("c-test")

    return asyncio.run(scenario())


def _payloads(messages: list[dict]) -> str:
    return repr(messages)


def test_user_topic_for_another_account_is_refused_without_profile_data():
    sent = _run_user_subscription(authenticated_as=1, topic_user_id=2, principal_id=1)
    assert "FORBIDDEN" in _payloads(sent)
    assert "me@example.test" not in _payloads(sent)
    from zerg.websocket.manager import topic_manager

    assert "user:2" not in topic_manager.topic_subscriptions or not topic_manager.topic_subscriptions["user:2"]


@pytest.mark.parametrize("topic_user_id", [0, -1])
def test_non_positive_user_topics_are_refused(topic_user_id):
    sent = _run_user_subscription(authenticated_as=1, topic_user_id=topic_user_id, principal_id=1)
    assert "FORBIDDEN" in _payloads(sent)


def test_user_topic_for_the_authenticated_account_still_gets_its_profile():
    sent = _run_user_subscription(authenticated_as=1, topic_user_id=1, principal_id=1)
    assert "me@example.test" in _payloads(sent)
    assert "FORBIDDEN" not in _payloads(sent)


def test_other_and_missing_accounts_get_the_same_answer():
    # No existence oracle: a real other account and a made-up one are refused alike.
    for topic_user_id in (2, 999):
        sent = _payloads(_run_user_subscription(authenticated_as=1, topic_user_id=topic_user_id, principal_id=1))
        assert "FORBIDDEN" in sent
        assert "NOT_FOUND" not in sent


# ---------------------------------------------------------------------------
# Directed input target boundary
# ---------------------------------------------------------------------------


def _snapshot(device: str, project: str | None):
    return SimpleNamespace(id=UUID(int=1), device_id=device, project=project)


def test_directed_input_allows_same_device():
    from zerg.routers.agents_sessions import _require_directed_input_target_allowed

    _require_directed_input_target_allowed(_snapshot("cube", "a"), _snapshot("cube", "b"))


def test_directed_input_allows_same_project_on_another_machine():
    from zerg.routers.agents_sessions import _require_directed_input_target_allowed

    _require_directed_input_target_allowed(_snapshot("cube", "zerg"), _snapshot("cinder", "zerg"))


def test_directed_input_refuses_other_machine_and_other_project():
    from zerg.routers.agents_sessions import _require_directed_input_target_allowed

    with pytest.raises(HTTPException) as caught:
        _require_directed_input_target_allowed(_snapshot("cube", "zerg"), _snapshot("cinder", "finance"))
    assert caught.value.status_code == 403
    assert caught.value.detail["code"] == "directed_input_target_not_allowed"


def test_directed_input_does_not_match_two_missing_projects_or_devices():
    from zerg.routers.agents_sessions import _require_directed_input_target_allowed

    with pytest.raises(HTTPException):
        _require_directed_input_target_allowed(_snapshot("", None), _snapshot("", None))


def test_directed_input_create_refuses_cross_machine_cross_project_target(monkeypatch):
    from zerg.routers.agents_sessions import _create_directed_input_for_actor

    source = SimpleNamespace(id=UUID(int=11), device_id="cube", project="zerg")
    target = SimpleNamespace(id=UUID(int=12), device_id="cinder", project="finance", catalog_facts={})
    monkeypatch.setattr("zerg.services.live_control_catalog.load_live_control_session_snapshot", lambda *_a, **_k: target)

    async def must_not_run(*_args, **_kwargs):
        raise AssertionError("a refused target must not reach the catalog")

    monkeypatch.setattr("zerg.routers.agents_sessions._directed_input_call", must_not_run)
    with pytest.raises(HTTPException) as caught:
        asyncio.run(
            _create_directed_input_for_actor(
                owner_id=7,
                source_session=source,
                target_session_id=target.id,
                text="hi",
                client_request_id="req-1",
                reply_to_id=None,
            )
        )
    assert caught.value.status_code == 403
