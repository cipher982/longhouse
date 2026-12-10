"""http_request_seconds: route templates, status classes, streams excluded."""

from __future__ import annotations

import os

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from fastapi import APIRouter  # noqa: E402
from fastapi import FastAPI  # noqa: E402
from fastapi import HTTPException  # noqa: E402
from fastapi.responses import StreamingResponse  # noqa: E402
from fastapi.testclient import TestClient  # noqa: E402
from prometheus_client import REGISTRY  # noqa: E402

from zerg.middleware.request_metrics import RequestMetricsMiddleware  # noqa: E402
from zerg.speed import ledger  # noqa: E402


def _count(route: str, method: str = "GET", status_class: str = "2xx") -> float:
    return REGISTRY.get_sample_value("http_request_seconds_count", {"route": route, "method": method, "status_class": status_class}) or 0.0


def _app() -> FastAPI:
    app = FastAPI()
    api = FastAPI()
    router = APIRouter(prefix="/probe")

    @router.get("/sessions/{session_id}/thing")
    def thing(session_id: str):
        return {"id": session_id}

    @router.post("/broken")
    def broken():
        raise HTTPException(status_code=503, detail="nope")

    @router.get("/events")
    def events():
        return StreamingResponse(iter([b"data: x\n\n"]), media_type="text/event-stream")

    api.include_router(router)
    app.mount("/api", api)
    app.add_middleware(RequestMetricsMiddleware)
    return app


def test_requests_are_labelled_by_route_template_not_raw_path():
    ledger.take_exemplars()
    client = TestClient(_app())
    before = _count("/api/probe/sessions/{session_id}/thing")
    for session_id in ("a", "b", "c"):
        assert client.get(f"/api/probe/sessions/{session_id}/thing").status_code == 200
    assert _count("/api/probe/sessions/{session_id}/thing") == before + 3
    assert (
        REGISTRY.get_sample_value(
            "http_request_seconds_count", {"route": "/api/probe/sessions/a/thing", "method": "GET", "status_class": "2xx"}
        )
        is None
    )
    # A route with a session id keeps the slowest requests as exemplars.
    exemplars = ledger.take_exemplars()
    key = next(key for key in exemplars if key[0] == "http_request_seconds" and "probe/sessions" in key[1])
    assert {item[2] for item in exemplars[key]} == {"a", "b", "c"}


def test_status_class_and_unmatched_routes_are_bounded_labels():
    client = TestClient(_app())
    before_error = _count("/api/probe/broken", "POST", "5xx")
    before_unmatched = _count("unmatched", "GET", "4xx")
    assert client.post("/api/probe/broken").status_code == 503
    assert client.get("/api/no/such/path").status_code == 404
    assert _count("/api/probe/broken", "POST", "5xx") == before_error + 1
    assert _count("unmatched", "GET", "4xx") == before_unmatched + 1


def test_event_streams_are_not_timed():
    client = TestClient(_app())
    with client.stream("GET", "/api/probe/events") as response:
        assert response.status_code == 200
        list(response.iter_lines())
    assert _count("/api/probe/events") == 0.0


def test_the_served_app_labels_mounted_api_routes_by_template():
    from zerg.main import app

    client = TestClient(app)
    before = sum(_count("/api/speed", "GET", status) for status in ("2xx", "4xx", "5xx"))
    client.get("/api/speed")
    # Whatever auth decides, the request is attributed to the route template
    # through every middleware in front of the router.
    assert sum(_count("/api/speed", "GET", status) for status in ("2xx", "4xx", "5xx")) == before + 1


def test_hosted_proxied_requests_keep_route_template_not_unmatched(monkeypatch):
    """ForwardedProtoMiddleware must not copy scope and hide route templates from RequestMetricsMiddleware."""
    import asyncio

    import httpx

    from zerg.main import app

    monkeypatch.setenv("CONTROL_PLANE_URL", "https://control.longhouse.ai")
    before_matched = sum(_count("/api/speed", "GET", status) for status in ("2xx", "4xx", "5xx"))
    before_unmatched = sum(_count("unmatched", "GET", status) for status in ("2xx", "4xx", "5xx"))

    async def _send():
        transport = httpx.ASGITransport(app=app, client=("10.0.19.2", 41234))
        async with httpx.AsyncClient(transport=transport, base_url="http://testserver") as client:
            return await client.get("/api/speed", headers={"X-Forwarded-Proto": "https"})

    asyncio.run(_send())
    assert sum(_count("/api/speed", "GET", status) for status in ("2xx", "4xx", "5xx")) == before_matched + 1
    assert sum(_count("unmatched", "GET", status) for status in ("2xx", "4xx", "5xx")) == before_unmatched
