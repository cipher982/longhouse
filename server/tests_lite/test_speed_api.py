"""GET /api/speed, writer.stats.v2, the paint and web-vitals beacons, and the selfcheck verdict."""

from __future__ import annotations

import asyncio
import time

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from prometheus_client import REGISTRY

from tests_lite.live_catalog_harness import live_catalog  # noqa: F401
from zerg.speed import ledger
from zerg.speed.buckets import LATENCY_BUCKETS_SECONDS
from zerg.speed.ledger import MinuteRow


def _bucket(seconds: float) -> str:
    return repr(next(bound for bound in LATENCY_BUCKETS_SECONDS if bound >= seconds))


def _row(metric: str, labels: dict[str, str], seconds: float, count: int) -> MinuteRow:
    return MinuteRow(metric=metric, labels=ledger.labels_key(labels), buckets=[(_bucket(seconds), count)], count=count, sum=seconds * count)


@pytest.fixture()
def speed_store(tmp_path, monkeypatch):
    monkeypatch.setattr(ledger, "_store", None)
    monkeypatch.setattr(ledger, "_scraper", None)
    scraper = ledger.start_speed_ledger(tmp_path / "speed.db")
    assert scraper is not None
    yield ledger.get_speed_store()
    ledger.stop_speed_ledger()


def _seed(store, now: float) -> None:
    minute = int(now // 60) * 60 - 120
    store.write_minute(
        minute,
        "test-start",
        [
            _row("http_request_seconds", {"route": "/api/timeline/sessions", "method": "GET", "status_class": "2xx"}, 0.04, 30),
            _row("http_request_seconds", {"route": "/api/timeline/sessions", "method": "GET", "status_class": "5xx"}, 0.9, 10),
            _row("http_request_seconds", {"route": "/api/health", "method": "GET", "status_class": "2xx"}, 0.002, 5),
            _row("stream_push_seconds", {"stream": "timeline"}, 0.6, 25),
            _row("timeline_paint_seconds", {"surface": "web", "view": "rail", "hop": "arrival"}, 0.02, 25),
            _row("timeline_paint_seconds", {"surface": "web", "view": "rail", "hop": "server"}, 0.05, 25),
            _row("web_vitals_seconds", {"name": "LCP", "page": "timeline"}, 1.2, 3),
        ],
        {("stream_push_seconds", ledger.labels_key({"stream": "timeline"})): [(0.6, "session", "11111111-1111-4111-8111-111111111111")]},
        now=now,
    )


def test_writer_stats_rpc_reports_live_state_and_mergeable_histograms(live_catalog):  # noqa: F811
    result = live_catalog.rpc("writer.stats.v2")
    assert result["writer"]["max_depth"] > 0
    assert "rejected_busy" in result["writer"]
    for key in ("queue_wait", "exec"):
        histogram = result["histograms"][key]
        assert histogram["bounds"] == list(LATENCY_BUCKETS_SECONDS)
        assert len(histogram["counts"]) == len(LATENCY_BUCKETS_SECONDS) + 1


def test_speed_report_over_http(live_catalog, speed_store):  # noqa: F811
    now = time.time()
    _seed(speed_store, now)
    owner_id = live_catalog.create_user("speed@example.test")
    cookie = live_catalog.browser_cookie(owner_id=owner_id, email="speed@example.test")

    with live_catalog.http_client() as client:
        response = client.get("/speed", params={"window": "1h"}, cookies={"longhouse_session": cookie})
        assert client.get("/speed", params={"window": "2h"}, cookies={"longhouse_session": cookie}).status_code == 422
        assert client.get("/speed").status_code in {401, 403}

    assert response.status_code == 200, response.text
    body = response.json()
    assert body["window"] == "1h" and body["window_seconds"] == 3600
    assert body["ledger"]["available"] is True and body["ledger"]["minutes"] == 1
    slos = {slo["id"]: slo for slo in body["slos"]}
    assert slos["state_push"]["status"] == "fail" and slos["state_push"]["n"] == 25
    assert slos["client_paint"]["status"] == "pass"
    assert slos["catalog_queue_wait"]["status"] == "no_data"
    assert slos["timeline_first_page"]["n"] == 40
    routes = {(row["route"], row["method"]): row for row in body["routes"]}
    timeline = routes[("/api/timeline/sessions", "GET")]
    assert timeline["n"] == 40 and timeline["error_pct"] == 25.0
    assert body["routes"][0]["route"] == "/api/timeline/sessions"  # by volume
    hops = {hop["hop"]: hop for hop in body["waterfall"]}
    assert [hop["hop"] for hop in body["waterfall"]] == ["machine_ship", "ingest_age", "catalog_queue", "catalog_exec", "push", "paint"]
    assert hops["push"]["n"] == 25 and hops["paint"]["n"] == 25
    assert hops["ingest_age"]["diagnostic"] is True
    assert body["exemplars"][0]["ref_id"] == "11111111-1111-4111-8111-111111111111"
    vitals = {vital["name"]: vital for vital in body["web_vitals"]}
    assert vitals["LCP"]["n"] == 3 and vitals["CLS"]["n"] == 0
    # The writer stats come live from catalogd.
    assert body["catalog_writer"]["available"] is True
    assert body["catalog_writer"]["max_depth"] > 0


def test_selfcheck_carries_the_speed_verdict(speed_store, monkeypatch):
    from zerg.routers import telemetry

    _seed(speed_store, time.time())
    result = asyncio.run(telemetry.telemetry_selfcheck())

    assert result["speed"]["available"] is True
    assert [failure["id"] for failure in result["speed"]["failures"]] == ["state_push", "hot_api", "timeline_first_page"]
    assert result["ok"] is False


def test_selfcheck_speed_verdict_passes_without_a_ledger(monkeypatch):
    from zerg.speed.report import speed_selfcheck

    monkeypatch.setattr(ledger, "_store", None)
    assert speed_selfcheck() == {"ok": True, "available": False, "window": "1h", "failures": [], "slos": []}


def _beacon_client() -> TestClient:
    from zerg.routers.telemetry import beacon_router

    app = FastAPI()
    app.include_router(beacon_router)
    return TestClient(app)


def _sample(name: str, labels: dict[str, str]) -> float:
    return REGISTRY.get_sample_value(f"{name}_count", labels) or 0.0


def test_timeline_paint_beacon_observes_both_hops_and_drops_an_implausible_server_hop():
    arrival = {"surface": "web", "view": "rail", "hop": "arrival"}
    server = {"surface": "web", "view": "rail", "hop": "server"}
    before = (_sample("timeline_paint_seconds", arrival), _sample("timeline_paint_seconds", server))
    now_ms = int(time.time() * 1000)
    response = _beacon_client().post(
        "/telemetry/timeline-paint",
        json={
            "surface": "web",
            "clock_skew_ms": 1000,
            "samples": [
                {
                    "view": "rail",
                    "session_id": "s-1",
                    "arrival_to_paint_ms": 16.0,
                    "server_now_ms": now_ms - 40,
                    "painted_at_ms": now_ms + 1000,
                },
                # Paint "before" the server wrote it by more than noise: no server hop.
                {"view": "rail", "arrival_to_paint_ms": 12.0, "server_now_ms": now_ms + 5000, "painted_at_ms": now_ms},
            ],
        },
    )
    assert response.status_code == 200 and response.json() == {"accepted": 2}
    assert _sample("timeline_paint_seconds", arrival) == before[0] + 2
    assert _sample("timeline_paint_seconds", server) == before[1] + 1


def test_web_vitals_beacon_observes_histograms_with_a_bounded_page_label():
    lcp = {"name": "LCP", "page": "timeline"}
    cls = {"page": "timeline"}
    before = (
        _sample("web_vitals_seconds", lcp),
        _sample("web_vitals_cls", cls),
        _sample("web_vitals_seconds", {"name": "TTFB", "page": "other"}),
    )
    client = _beacon_client()
    response = client.post(
        "/telemetry/web-vitals",
        json={"page": "/timeline/abc", "vitals": [{"name": "LCP", "value": 1234.0}, {"name": "CLS", "value": 0.02}]},
    )
    assert response.status_code == 200
    client.post("/telemetry/web-vitals", json={"page": "/some/unknown/page", "vitals": [{"name": "TTFB", "value": 80.0}]})
    assert _sample("web_vitals_seconds", lcp) == before[0] + 1
    assert _sample("web_vitals_cls", cls) == before[1] + 1
    assert _sample("web_vitals_seconds", {"name": "TTFB", "page": "other"}) == before[2] + 1
