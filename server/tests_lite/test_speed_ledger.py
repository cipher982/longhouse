"""Speed ledger: buckets, the self-scraper, speed.db, percentiles and the SLO registry."""

from __future__ import annotations

import math
import time
from pathlib import Path

import pytest
from prometheus_client import CollectorRegistry
from prometheus_client import Histogram

from zerg.speed import ledger
from zerg.speed.buckets import LATENCY_BUCKETS_SECONDS
from zerg.speed.query import MergedHistogram
from zerg.speed.query import merge
from zerg.speed.query import min_samples_for
from zerg.speed.query import slo_result
from zerg.speed.query import speed_verdict
from zerg.speed.slos import SpeedSlo
from zerg.speed.slos import load_slos
from zerg.speed.slos import parse_slos
from zerg.speed.slos import parse_speed_config

MINUTE = 1_800_000_000  # a whole minute, in unix seconds


def _histogram(registry: CollectorRegistry, name: str = "probe_seconds") -> Histogram:
    return Histogram(name, "probe", labelnames=("kind",), buckets=LATENCY_BUCKETS_SECONDS, registry=registry)


def _scraper(tmp_path: Path, registry: CollectorRegistry, epoch=lambda: None) -> ledger.SpeedScraper:
    return ledger.SpeedScraper(ledger.SpeedStore(tmp_path / "speed.db"), registry=registry, external_epoch=epoch)


def _merged(store: ledger.SpeedStore, metric: str, **labels: str) -> MergedHistogram:
    return merge(store.read_merged(since_minute=0), metric, labels)


@pytest.fixture(autouse=True)
def _no_leftover_exemplars():
    ledger.take_exemplars()
    yield
    ledger.take_exemplars()


def test_buckets_are_log_spaced_from_one_millisecond_to_a_minute():
    bounds = LATENCY_BUCKETS_SECONDS
    assert bounds[0] == 0.001 and bounds[-1] == 60.0
    assert list(bounds) == sorted(set(bounds))
    ratios = [b / a for a, b in zip(bounds, bounds[1:])]
    # Every step is about 1.3x, so half a bucket is at most ~14 % error.
    assert all(1.25 <= ratio <= 1.32 for ratio in ratios), ratios


def test_scraper_writes_only_what_moved_since_the_previous_flush(tmp_path):
    registry = CollectorRegistry()
    histogram = _histogram(registry)
    scraper = _scraper(tmp_path, registry)

    histogram.labels(kind="a").observe(0.010)
    histogram.labels(kind="a").observe(0.020)
    assert scraper.flush(now=MINUTE + 0.5) == 1
    histogram.labels(kind="a").observe(0.030)
    histogram.labels(kind="b").observe(5.0)
    assert scraper.flush(now=MINUTE + 60.5) == 2
    assert scraper.flush(now=MINUTE + 120.5) == 0  # nothing moved: nothing written

    a = _merged(scraper.store, "probe_seconds", kind="a")
    assert a.count == 3 and math.isclose(a.sum, 0.06, rel_tol=1e-9)
    assert sum(a.buckets.values()) == 3
    assert _merged(scraper.store, "probe_seconds", kind="b").count == 1
    rows = scraper.store._conn.execute("SELECT minute, start_id FROM speed_minute ORDER BY minute").fetchall()
    # A flush just after a boundary is the minute that ended.
    assert [minute for minute, _start in rows] == [MINUTE - 60, MINUTE, MINUTE]
    assert {start for _minute, start in rows} == {scraper.start_id}


def test_a_restarted_process_counts_from_zero_and_a_counter_that_drops_is_a_reset(tmp_path):
    registry = CollectorRegistry()
    histogram = _histogram(registry)
    first = _scraper(tmp_path, registry)
    for _ in range(4):
        histogram.labels(kind="a").observe(0.01)
    first.flush(now=MINUTE + 0.5)

    # A new process: fresh counters, fresh scraper, same speed.db. Its first
    # flush is a real delta, never a baseline.
    registry = CollectorRegistry()
    histogram = _histogram(registry)
    second = ledger.SpeedScraper(first.store, registry=registry, external_epoch=lambda: None)
    histogram.labels(kind="a").observe(0.01)
    second.flush(now=MINUTE + 60.5)
    assert second.start_id != first.start_id
    assert _merged(second.store, "probe_seconds", kind="a").count == 5

    histogram.labels(kind="a").observe(0.01)
    histogram.labels(kind="a").observe(0.01)
    second.flush(now=MINUTE + 120.5)
    assert _merged(second.store, "probe_seconds", kind="a").count == 7

    # Same scraper, but the series went backwards (a re-registered metric):
    # the new value is all new.
    registry.unregister(histogram)
    histogram = _histogram(registry)
    histogram.labels(kind="a").observe(0.01)
    second.flush(now=MINUTE + 180.5)
    assert _merged(second.store, "probe_seconds", kind="a").count == 8


def test_external_counters_are_a_baseline_on_first_sight_and_reset_with_a_new_boot(tmp_path):
    registry = CollectorRegistry()
    external = Histogram("catalog_writer_queue_wait_seconds", "x", buckets=LATENCY_BUCKETS_SECONDS, registry=registry)
    boot = {"id": "boot-1"}
    scraper = _scraper(tmp_path, registry, epoch=lambda: boot["id"])
    for _ in range(10):
        external.observe(0.002)  # catalogd's lifetime before this server started

    scraper.flush(now=MINUTE + 0.5)
    assert _merged(scraper.store, "catalog_writer_queue_wait_seconds").count == 0

    external.observe(0.002)
    scraper.flush(now=MINUTE + 60.5)
    assert _merged(scraper.store, "catalog_writer_queue_wait_seconds").count == 1

    # catalogd restarted and has already counted 12 writes: all of them are new.
    registry.unregister(external)
    external = Histogram("catalog_writer_queue_wait_seconds", "x", buckets=LATENCY_BUCKETS_SECONDS, registry=registry)
    for _ in range(12):
        external.observe(0.002)
    boot["id"] = "boot-2"
    scraper.flush(now=MINUTE + 120.5)
    assert _merged(scraper.store, "catalog_writer_queue_wait_seconds").count == 13


def test_exemplars_keep_the_five_slowest_per_series_and_flush_with_the_minute(tmp_path):
    registry = CollectorRegistry()
    histogram = _histogram(registry)
    scraper = _scraper(tmp_path, registry)
    for index in range(8):
        ledger.observe(histogram, 0.01 * (index + 1), {"kind": "a"}, exemplar=("session", f"s{index}"))
    ledger.observe(histogram, 9.0, {"kind": "a"}, exemplar=("session", None))  # no ref: no exemplar

    scraper.flush(now=MINUTE + 0.5)

    slowest = scraper.store.read_exemplars(since_minute=0, limit=10)
    assert [item["ref_id"] for item in slowest] == ["s7", "s6", "s5", "s4", "s3"]
    assert slowest[0] == {
        "minute": MINUTE - 60,
        "metric": "probe_seconds",
        "labels": {"kind": "a"},
        "value_ms": 80.0,
        "ref_kind": "session",
        "ref_id": "s7",
    }
    assert ledger.take_exemplars() == {}  # flushed, not kept for the next minute


def test_rows_older_than_fourteen_days_are_pruned(tmp_path):
    registry = CollectorRegistry()
    histogram = _histogram(registry)
    scraper = _scraper(tmp_path, registry)
    histogram.labels(kind="a").observe(0.01)
    scraper.flush(now=MINUTE + 0.5)
    histogram.labels(kind="a").observe(0.01)
    scraper.flush(now=MINUTE + ledger.RETENTION_SECONDS + 120.5)

    minutes = [row[0] for row in scraper.store._conn.execute("SELECT minute FROM speed_minute")]
    assert minutes == [MINUTE + ledger.RETENTION_SECONDS + 60]


def test_hours_older_than_an_hour_compact_to_one_row_per_series_without_losing_counts(tmp_path):
    store = ledger.SpeedStore(tmp_path / "speed.db")
    hour = (MINUTE // 3600) * 3600
    labels = ledger.labels_key({"kind": "a"})
    for offset in range(0, 3 * 3600, 60):  # three hours of minutes
        rows = [ledger.MinuteRow(metric="probe_seconds", labels=labels, buckets=[("0.0106", 2), ("0.0138", 1)], count=3, sum=0.03)]
        exemplars = {("probe_seconds", labels): [(0.001 * (offset // 60), "session", f"s{offset // 60}")]}
        store.write_minute(hour + offset, "start", rows, exemplars, now=hour + offset + 1)

    # Half an hour into the third hour, only the first hour ended over an hour ago.
    now = hour + 2 * 3600 + 1800
    assert store.compact(now=now) == 1
    spans = store._conn.execute("SELECT span, COUNT(*) FROM speed_minute GROUP BY span ORDER BY span").fetchall()
    assert spans == [(60, 120), (3600, 1)]
    merged = merge(store.read_merged(since_minute=0), "probe_seconds", {"kind": "a"})
    assert merged.count == 3 * 180 and merged.buckets == {"0.0106": 360, "0.0138": 180}
    first_hour_exemplars = store._conn.execute("SELECT COUNT(*) FROM speed_exemplar WHERE minute < ?", (hour + 3600,)).fetchone()[0]
    assert first_hour_exemplars == ledger.EXEMPLARS_PER_SERIES
    assert store.read_exemplars(since_minute=0, limit=1)[0]["ref_id"] == "s179"
    # Compacting again finds nothing new; the one-hour window never reads a rollup.
    assert store.compact(now=now) == 0
    # An hour row counts as the minutes it merged, not as one minute.
    assert store.covered_minutes() == 180
    assert store.extent()["minutes"] == 180
    assert store.covered_minutes(since_minute=hour + 3600) == 120
    recent = merge(store.read_merged(since_minute=now - 3600), "probe_seconds")
    assert recent.count == 3 * 90  # minutes from 1:30 on, all still minute rows


def test_percentiles_from_stored_buckets_are_within_the_bucket_error(tmp_path):
    registry = CollectorRegistry()
    histogram = _histogram(registry)
    scraper = _scraper(tmp_path, registry)
    values = [0.001 * (1.01**index) for index in range(900)]  # 1 ms .. ~7.7 s, log-uniform
    for value in values:
        histogram.labels(kind="a").observe(value)
    scraper.flush(now=MINUTE + 0.5)

    merged = _merged(scraper.store, "probe_seconds", kind="a")
    ordered = sorted(values)
    for q in (0.5, 0.95, 0.99):
        exact = ordered[int(q * len(ordered)) - 1]
        assert abs(merged.quantile_seconds(q) - exact) / exact < 0.15, q


def test_values_above_the_top_bound_read_as_the_top_bound():
    merged = MergedHistogram()
    merged.add({"60.0": 1, "+Inf": 3}, 4, 400.0)
    assert merged.quantile_seconds(0.95) == 60.0


def test_a_partial_hour_rollup_counts_only_the_minutes_it_had(tmp_path):
    store = ledger.SpeedStore(tmp_path / "speed.db")
    hour = (MINUTE // 3600) * 3600
    labels = ledger.labels_key({"kind": "a"})
    for offset in range(0, 20 * 60, 60):  # the server was up for 20 minutes of the hour
        store.write_minute(
            hour + offset, "start", [ledger.MinuteRow("probe_seconds", labels, [("0.0106", 1)], 1, 0.01)], {}, now=hour + offset
        )
    assert store.compact(now=hour + 3 * 3600) == 1
    assert store.covered_minutes() == 20


def test_a_ledger_from_before_the_minutes_column_is_upgraded_in_place(tmp_path):
    import sqlite3

    path = tmp_path / "speed.db"
    old = sqlite3.connect(path)
    old.executescript(
        "CREATE TABLE speed_minute (minute INTEGER NOT NULL, start_id TEXT NOT NULL, metric TEXT NOT NULL, labels TEXT NOT NULL,"
        " buckets TEXT NOT NULL, count INTEGER NOT NULL, sum REAL NOT NULL, span INTEGER NOT NULL DEFAULT 60);"
        "INSERT INTO speed_minute VALUES (3600, 'rollup', 'probe_seconds', '{}', '[]', 1, 0.1, 3600);"
        "INSERT INTO speed_minute VALUES (7200, 's', 'probe_seconds', '{}', '[]', 1, 0.1, 60);"
    )
    old.commit()
    old.close()
    assert ledger.SpeedStore(path).covered_minutes() == 61  # an old rollup reads as a full hour


def test_percentiles_are_reported_only_with_enough_samples_to_mean_something():
    assert [min_samples_for(q) for q in (0.5, 0.75, 0.95, 0.99)] == [2, 4, 20, 100]
    merged = MergedHistogram()
    merged.add({"1.19": 3}, 3, 3.0)  # three page loads
    assert merged.quantile_ms(0.95) is not None  # the raw interpolation always answers
    assert merged.reported_ms(0.50) is not None
    assert merged.reported_ms(0.75) is None and merged.reported_ms(0.95) is None
    merged.add({"1.19": 17}, 17, 17.0)
    assert merged.reported_ms(0.95) is not None and merged.reported_ms(0.99) is None


def test_count_above_counts_whole_buckets_past_a_bound():
    merged = MergedHistogram()
    merged.add({"0.0106": 50, "0.112": 2, "0.146": 3, "2.02": 1, "+Inf": 1}, 57, 70.0)
    assert merged.count_above(0.112) == 5  # (0.112, 0.146], (1.55, 2.02] and the overflow


def test_route_groups_pick_routes_by_prefix_minus_exclusions_and_feed_an_slo():
    config = parse_speed_config(
        {
            "route_group": [
                {"id": "interactive", "title": "Interactive", "prefixes": ["/api/timeline/"], "exclude": ["/api/timeline/x/export"]}
            ],
            "slo": [
                {
                    "id": "hot",
                    "title": "Hot",
                    "metric": "http_request_seconds",
                    "route_group": "interactive",
                    "percentile": 95,
                    "target_ms": 250,
                }
            ],
        }
    )
    assert config.route_group_of("/api/timeline/sessions") == "interactive"
    assert config.route_group_of("/api/timeline/x/export") == "other"
    assert config.route_group_of("/api/agents/sessions/{session_id}/events") == "other"
    rows = [
        ("http_request_seconds", {"route": "/api/timeline/sessions", "method": "GET"}, {"0.0512": 20}, 20, 1.0),
        ("http_request_seconds", {"route": "/api/agents/sessions/{session_id}/events", "method": "GET"}, {"0.0013": 500}, 500, 0.6),
    ]
    result = slo_result(config.slos[0], rows)
    assert result["n"] == 20 and result["route_group"] == "interactive"
    assert result["value_ms"] > 40  # the machine poller's 500 fast requests no longer hide it
    with pytest.raises(ValueError, match="route_group"):
        parse_speed_config(
            {"slo": [{"id": "x", "title": "x", "metric": "http_request_seconds", "route_group": "nope", "percentile": 95, "target_ms": 1}]}
        )


def _slo(**overrides) -> SpeedSlo:
    values = {
        "id": "probe",
        "title": "Probe",
        "metric": "probe_seconds",
        "labels": {"kind": "a"},
        "percentile": 95,
        "target_ms": 100.0,
        "min_samples": 20,
        "diagnostic": False,
        "description": "",
    }
    return SpeedSlo(**{**values, **overrides})


def _rows(count: int, seconds: float, kind: str = "a") -> list:
    bucket = next(bound for bound in LATENCY_BUCKETS_SECONDS if bound >= seconds)
    return [("probe_seconds", {"kind": kind}, {repr(bucket): count}, count, count * seconds)]


def test_slo_status_is_no_data_below_min_samples_then_pass_or_fail():
    assert slo_result(_slo(), _rows(19, 0.5))["status"] == "no_data"
    assert slo_result(_slo(), _rows(20, 0.05))["status"] == "pass"
    failing = slo_result(_slo(), _rows(20, 0.5))
    assert failing["status"] == "fail" and failing["n"] == 20 and failing["value_ms"] > 100
    assert slo_result(_slo(), _rows(50, 0.5, kind="b"))["status"] == "no_data"  # label filter


def test_selfcheck_verdict_fails_only_non_diagnostic_slos_over_target_with_twenty_samples():
    slos = [_slo(), _slo(id="advisory", diagnostic=True), _slo(id="thin", min_samples=5)]
    assert speed_verdict(slos, _rows(20, 0.05))["ok"] is True
    verdict = speed_verdict(slos, _rows(20, 0.5))
    assert verdict["ok"] is False
    assert [failure["id"] for failure in verdict["failures"]] == ["probe", "thin"]
    # Fewer than 20 samples never fails the selfcheck, whatever min_samples says.
    assert speed_verdict(slos, _rows(10, 0.5))["ok"] is True
    # Each SLO row carries its target, so a pager can judge how far over it is.
    probe = next(slo for slo in verdict["slos"] if slo["id"] == "probe")
    assert probe["status"] == "fail" and probe["target_ms"] == _slo().target_ms and probe["value_ms"] > probe["target_ms"]


def test_selfcheck_verdict_flags_broken_http_route_labeling_on_unmatched_2xx_writes():
    # Static files can answer GET 2xx as unmatched, so GET alone must not fail the verdict.
    get_only = [("http_request_seconds", {"route": "unmatched", "method": "GET", "status_class": "2xx"}, {"0.05": 50}, 50, 2.5)]
    assert speed_verdict([], get_only)["ok"] is True
    assert speed_verdict([], get_only)["unmatched_write_2xx"] == 0

    # A 2xx POST/PUT/PATCH labelled unmatched means middleware hid scope["route"].
    broken = [("http_request_seconds", {"route": "unmatched", "method": "POST", "status_class": "2xx"}, {"0.05": 25}, 25, 1.25)]
    verdict = speed_verdict([], broken)
    assert verdict["ok"] is False
    assert verdict["unmatched_write_2xx"] == 25
    assert verdict["failures"] == [{"id": "http_route_labeling", "n": 25}]


def test_the_shipped_slo_registry_loads_and_names_real_metrics():
    from zerg import metrics

    slos = load_slos()
    ids = {slo.id for slo in slos}
    assert {
        "state_push",
        "machine_sessions_push",
        "client_paint",
        "hot_api",
        "timeline_first_page",
        "session_detail",
        "catalog_queue_wait",
        "durable_ack",
    } <= ids
    machine = next(slo for slo in slos if slo.id == "machine_sessions_push")
    assert (machine.metric, machine.labels, machine.diagnostic) == ("stream_push_seconds", {"stream": "machine_sessions"}, False)
    known = {"catalog_writer_queue_wait_seconds"} | {
        getattr(value, "_name") for value in vars(metrics).values() if isinstance(value, Histogram)
    }
    assert {slo.metric for slo in slos} <= known
    assert next(slo for slo in slos if slo.id == "durable_ack").diagnostic is True
    hot_api = next(slo for slo in slos if slo.id == "hot_api")
    assert hot_api.route_group is not None and hot_api.route_group.id == "interactive"
    for machine_route in (
        "/api/agents/sessions/{session_id}/events",
        "/api/agents/sessions/{session_id}/archive-bundle",
        "/metrics",
        "/api/health",
    ):
        assert not hot_api.route_group.matches(machine_route)
    assert hot_api.route_group.matches("/api/timeline/sessions/{session_id}/workspace")


def test_slo_registry_rejects_an_unsupported_percentile():
    with pytest.raises(ValueError, match="percentile"):
        parse_slos({"slo": [{"id": "x", "title": "x", "metric": "m", "percentile": 90, "target_ms": 1}]})


def test_push_ring_is_bounded_per_session_and_across_sessions(monkeypatch):
    monkeypatch.setattr(ledger, "_pushes", type(ledger._pushes)())
    for index in range(ledger.PUSH_RING_PER_SESSION + 5):
        ledger.record_session_push("s-1", "timeline", 0.001 * index, published_at_ms=1)
    assert len(ledger.session_pushes("s-1")) == ledger.PUSH_RING_PER_SESSION
    for index in range(ledger.PUSH_RING_SESSIONS + 1):
        ledger.record_session_push(f"other-{index}", "workspace", 0.001, published_at_ms=1)
    assert ledger.session_pushes("s-1") == []  # least recently pushed session evicted
    assert len(ledger._pushes) == ledger.PUSH_RING_SESSIONS


def test_observe_push_times_from_the_earliest_wake(monkeypatch):
    from types import SimpleNamespace

    from prometheus_client import REGISTRY

    monkeypatch.setattr(ledger, "_pushes", type(ledger._pushes)())
    before = REGISTRY.get_sample_value("stream_push_seconds_count", {"stream": "probe"}) or 0.0
    now = time.monotonic()
    wakes = [SimpleNamespace(published_at=now - 0.2, published_at_ms=111), SimpleNamespace(published_at=now - 0.05, published_at_ms=222)]
    published = ledger.earliest_publish(wakes)
    assert published == (now - 0.2, 111)
    assert ledger.earliest_publish([SimpleNamespace(payload={})]) is None  # unstamped messages are ignored

    ledger.observe_push("probe", published, session_id="s-9")

    assert REGISTRY.get_sample_value("stream_push_seconds_count", {"stream": "probe"}) == before + 1
    (push,) = ledger.session_pushes("s-9")
    assert push["stream"] == "probe" and push["push_ms"] >= 200 and push["published_at_ms"] == 111


def test_a_wake_replayed_from_before_the_subscription_is_not_a_push(monkeypatch):
    """A reconnect replays buffered wakes; their age is the client's absence, not push latency."""
    from prometheus_client import REGISTRY

    monkeypatch.setattr(ledger, "_pushes", type(ledger._pushes)())
    before = REGISTRY.get_sample_value("stream_push_seconds_count", {"stream": "replay-probe"}) or 0.0
    subscribed_at = time.monotonic()
    replayed = (subscribed_at - 290.0, 1)
    live = (subscribed_at + 0.001, 2)

    ledger.observe_push("replay-probe", replayed, session_id="s-r", subscribed_at=subscribed_at)
    assert (REGISTRY.get_sample_value("stream_push_seconds_count", {"stream": "replay-probe"}) or 0.0) == before
    assert ledger.session_pushes("s-r") == []

    ledger.observe_push("replay-probe", live, session_id="s-r", subscribed_at=subscribed_at)
    assert REGISTRY.get_sample_value("stream_push_seconds_count", {"stream": "replay-probe"}) == before + 1


def test_writer_after_open_is_kept_once_per_restart_after_its_window_and_listed_newest_first(tmp_path, monkeypatch):
    store = ledger.SpeedStore(tmp_path / "speed.db")
    monkeypatch.setattr(ledger, "_store", store)
    monkeypatch.setattr(ledger, "_recorded_after_open", None)

    def snapshot(boot: str, opened_at: float, complete: bool, max_ms: float) -> dict:
        after = {"opened_at": opened_at, "window_s": 300.0, "complete": complete, "max_exec_ms": max_ms}
        after |= {"max_label": "prune_heartbeat_stamps", "held_ms": max_ms, "writes": 3, "holds_over_5s": 0}
        return {"runtime_boot_id": boot, "writer": {"after_open": after}}

    assert not ledger.record_writer_after_open(snapshot("a", MINUTE, False, 100.0), now=MINUTE + 60)
    assert ledger.record_writer_after_open(snapshot("a", MINUTE, True, 1_900.0), now=MINUTE + 360)
    assert not ledger.record_writer_after_open(snapshot("a", MINUTE, True, 1_900.0), now=MINUTE + 420)
    assert ledger.record_writer_after_open(snapshot("b", MINUTE + 900, True, 250.0), now=MINUTE + 1_260)

    recent = store.recent_after_open()
    assert [row["catalogd_boot_id"] for row in recent] == ["b", "a"]
    assert recent[1]["max_exec_ms"] == 1_900.0 and recent[1]["max_label"] == "prune_heartbeat_stamps"
    assert recent[0]["runtime_epoch"]  # the server's epoch, which deploy attempts record

    ledger.record_writer_after_open(snapshot("c", MINUTE + 15 * 86400, True, 5.0), now=MINUTE + 15 * 86400 + 360)
    assert [row["catalogd_boot_id"] for row in store.recent_after_open()] == ["c"]  # older than 14 days pruned
    store.close()
