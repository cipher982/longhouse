"""Transcript latency: the ship trace header, ingest and paint hops, the beacon and the report section."""

from __future__ import annotations

import time
from types import SimpleNamespace

from fastapi import FastAPI
from fastapi.testclient import TestClient
from prometheus_client import REGISTRY

from zerg.speed.buckets import LATENCY_BUCKETS_SECONDS
from zerg.speed.transcript_latency import HOPS
from zerg.speed.transcript_latency import newest_row_ms
from zerg.speed.transcript_latency import observe_ingest
from zerg.speed.transcript_latency import observe_paint
from zerg.speed.transcript_latency import parse_ship_trace
from zerg.speed.transcript_latency import transcript_path


def _count(hop: str) -> float:
    return REGISTRY.get_sample_value("transcript_latency_seconds_count", {"hop": hop}) or 0.0


def _sum_ms(hop: str) -> float:
    return (REGISTRY.get_sample_value("transcript_latency_seconds_sum", {"hop": hop}) or 0.0) * 1000.0


def test_parse_ship_trace_accepts_v1_and_rejects_anything_else():
    trace = parse_ship_trace("v1 o=100 l=110 q=120 s=130 t=150 n=40")
    assert trace is not None
    assert (trace.observed_at_ms, trace.latest_observed_at_ms, trace.enqueued_at_ms) == (100, 110, 120)
    assert (trace.started_at_ms, trace.sent_at_ms, trace.network_rtt_ms) == (130, 150, 40)
    assert parse_ship_trace("v1 o=1 l=2 q=3 s=4 t=5").network_rtt_ms is None
    assert trace.admitted_at_ms is None
    assert parse_ship_trace("v1 o=1 l=2 a=2 q=3 s=4 t=5").admitted_at_ms == 2
    for bad in (None, "", "v2 o=1 l=2 q=3 s=4 t=5", "v1 o=1 l=2", "v1 o=x l=2 q=3 s=4 t=5", "v1 junk", "v1 " + "o=1 " * 80):
        assert parse_ship_trace(bad) is None


def test_newest_row_is_the_latest_provider_time_in_ms():
    records = [SimpleNamespace(order_time_us=1_000_000), SimpleNamespace(order_time_us=3_500_000), SimpleNamespace(order_time_us=0)]
    assert newest_row_ms(records) == 3_500
    assert newest_row_ms([]) is None


def test_observe_ingest_times_each_hop_on_one_clock_and_returns_the_row_trace():
    hops = (
        "provider_to_seen",
        "engine_flush",
        "engine_coalesce",
        "engine_file_wait",
        "engine_wait",
        "engine_prepare",
        "engine_total",
        "upload",
        "server_host_render",
    )
    before = {hop: (_count(hop), _sum_ms(hop)) for hop in hops}
    # Taken 15 ms after the first event, queued 10 ms later when the file's previous envelope was acknowledged.
    trace = parse_ship_trace("v1 o=10000 l=10010 a=10015 q=10025 s=10030 t=10045 n=60")
    row = observe_ingest(
        trace,
        received_at=time.monotonic() - 0.05,
        stages_ms={"before_handler": 1.0, "parse": 4.0, "host_render": 9.0, "seal": 3.0, "catalog_commit": 12.0},
        newest_row_at_ms=9_990,
        host_rendered=False,
        session_id="s-1",
    )
    assert row["p"] == 20.0 and row["e"] == 35.0 and row["u"] == 30.0 and row["s"] >= 50.0
    delta = {hop: (_count(hop) - before[hop][0], _sum_ms(hop) - before[hop][1]) for hop in hops}
    assert delta["provider_to_seen"] == (1, 20.0)
    assert delta["engine_flush"] == (1, 25.0)
    assert delta["engine_coalesce"] == (1, 15.0)
    assert delta["engine_file_wait"] == (1, 10.0)
    assert delta["engine_wait"] == (1, 5.0)
    assert delta["engine_prepare"] == (1, 15.0)
    assert delta["upload"] == (1, 30.0)
    # Not host rendered: no host render sample at all.
    assert delta["server_host_render"] == (0, 0.0)


def test_observe_ingest_drops_catch_up_rows_and_a_missing_network_sample():
    trace = parse_ship_trace("v1 o=1000000 l=1000000 q=1000001 s=1000002 t=1000003")
    row = observe_ingest(
        trace,
        received_at=time.monotonic(),
        stages_ms={},
        newest_row_at_ms=1_000_000 - 3_600_000,  # an hour-old row: catch-up, not live
        host_rendered=True,
        session_id="s-1",
    )
    assert row["p"] is None and row["u"] is None and row["e"] == 3.0


def test_observe_paint_links_the_totals_only_when_every_hop_is_known():
    before = (_count("seen_to_paint"), _count("provider_to_paint"), _count("frame_to_client"))
    hops = observe_paint(
        session_id="s-1",
        trace={"p": 5.0, "e": 20.0, "u": 10.0, "s": 60.0},
        server_fanout_at_ms=1_000,
        frame_server_now_ms=1_004,
        browser_rtt_ms=30.0,
        wake_to_delta_ms=40.0,
        wake_to_rows_ms=50.0,
        commit_to_paint_ms=10.0,
        via="delta",
    )
    assert hops["publish_to_frame"] == 4.0 and hops["frame_to_client"] == 15.0
    assert hops["seen_to_paint"] == 20 + 10 + 60 + 4 + 15 + 50 + 10
    assert hops["provider_to_paint"] == hops["seen_to_paint"] + 5
    # No browser round trip yet (the first beacon): no frame hop, no totals.
    partial = observe_paint(
        session_id="s-1",
        trace={"p": None, "e": 20.0, "u": 10.0, "s": 60.0},
        server_fanout_at_ms=1_000,
        frame_server_now_ms=1_004,
        browser_rtt_ms=None,
        wake_to_delta_ms=None,
        wake_to_rows_ms=50.0,
        commit_to_paint_ms=10.0,
        via="http",
    )
    assert partial["seen_to_paint"] is None and partial["provider_to_paint"] is None
    assert (_count("seen_to_paint"), _count("provider_to_paint"), _count("frame_to_client")) == (
        before[0] + 1,
        before[1] + 1,
        before[2] + 1,
    )


def test_observe_paint_times_wake_to_delta_only_for_rows_a_pushed_delta_brought():
    # Browsers before the fix sent wake_to_delta_ms (about 0) for rows that came
    # with the wake itself, which hid how long pushed deltas take.
    before = _count("client_wake_to_delta")
    for via in ("wake", "http"):
        observe_paint(
            session_id="s-1",
            trace={"p": 5.0, "e": 20.0, "u": 10.0, "s": 60.0},
            server_fanout_at_ms=1_000,
            frame_server_now_ms=1_004,
            browser_rtt_ms=30.0,
            wake_to_delta_ms=0.2,
            wake_to_rows_ms=4.0,
            commit_to_paint_ms=10.0,
            via=via,
        )
    assert _count("client_wake_to_delta") == before
    observe_paint(
        session_id="s-1",
        trace={"p": 5.0, "e": 20.0, "u": 10.0, "s": 60.0},
        server_fanout_at_ms=1_000,
        frame_server_now_ms=1_004,
        browser_rtt_ms=30.0,
        wake_to_delta_ms=40.0,
        wake_to_rows_ms=50.0,
        commit_to_paint_ms=10.0,
        via="delta",
    )
    assert _count("client_wake_to_delta") == before + 1


def test_transcript_latency_beacon_observes_painted_rows(caplog):
    caplog.set_level("INFO", logger="longhouse.transcript_latency")
    from zerg.routers.telemetry import beacon_router

    app = FastAPI()
    app.include_router(beacon_router)
    before = _count("client_commit_to_paint")
    response = TestClient(app).post(
        "/telemetry/transcript-latency",
        json={
            "surface": "web",
            "rtt_ms": 24.0,
            "samples": [
                {
                    "session_id": "s-1",
                    "trace": {"p": 5, "e": 20, "u": 10, "s": 60, "commit_seq": 42, "stored_bytes": 513, "records": -1},
                    "server_fanout_at_ms": 1_000,
                    "frame_server_now_ms": 1_003,
                    "wake_to_delta_ms": 30,
                    "wake_to_rows_ms": 35,
                    "commit_to_paint_ms": 9,
                    "via": "delta",
                }
            ],
        },
    )
    assert response.status_code == 200 and response.json() == {"accepted": 1}
    assert float(response.headers["X-Longhouse-Server-Ms"]) >= 0
    assert _count("client_commit_to_paint") == before + 1
    assert "commit_seq=42 stored_bytes=513" in caplog.text
    assert "records=-1" not in caplog.text


def test_transcript_path_reports_every_hop_in_trip_order_with_p99():
    rows = [("transcript_latency_seconds", {"hop": "server_total"}, {repr(LATENCY_BUCKETS_SECONDS[20]): 150}, 150, 1.0)]
    path = transcript_path(rows)
    assert [hop["hop"] for hop in path] == [spec.hop for spec in HOPS]
    server = next(hop for hop in path if hop["hop"] == "server_total")
    assert server["n"] == 150 and server["p50_ms"] and server["p95_ms"] and server["p99_ms"]
    upload = next(hop for hop in path if hop["hop"] == "upload")
    assert upload["n"] == 0 and upload["p50_ms"] is None and upload["diagnostic"] is True
