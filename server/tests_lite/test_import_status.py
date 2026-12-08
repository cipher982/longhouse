"""The import status read: what a new user sees while 25,000 old sessions arrive."""

from __future__ import annotations

import json
import os
from datetime import datetime
from datetime import timedelta
from datetime import timezone

from cryptography.fernet import Fernet

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

import pytest

import zerg.services.agent_heartbeat_health as machine_health_service
from tests_lite.live_catalog_harness import apply_heartbeat as _apply_heartbeat
from tests_lite.live_catalog_harness import live_catalog  # noqa: F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: F401
from zerg.services import import_status
from zerg.services.agent_heartbeat_health import machine_transport_health_from_catalog_rows

GIB = 1024**3
SESSIONS = 25_000
TOTAL_BYTES = int(8.5 * GIB)


@pytest.fixture(autouse=True)
def _fresh_rate_samples():
    import_status.rate_tracker.clear()
    yield
    import_status.rate_tracker.clear()


@pytest.fixture(autouse=True)
def _restore_api_app_dependency_overrides():
    from zerg.main import api_app

    saved = dict(api_app.dependency_overrides)
    try:
        yield
    finally:
        api_app.dependency_overrides.clear()
        api_app.dependency_overrides.update(saved)


def history_import(*, state="importing", shipped_bytes=0, shipped_sessions=0, latest_block_kind=None, blocked=0):
    remaining = TOTAL_BYTES - shipped_bytes
    done = state == "current"
    return {
        "state": state,
        "inventory": {
            "schema_version": 1,
            "generation": 1,
            "content_sha256": "a" * 64,
            "observed_at": "2026-12-06T10:00:00Z",
            "scan_duration_ms": 900,
            "scan_error_count": 0,
            "source_count": SESSIONS,
            "source_bytes": TOTAL_BYTES,
            "wal_bytes": 0,
            "footprint_bytes": TOTAL_BYTES,
            "providers": [
                {
                    "provider": "claude",
                    "source_count": SESSIONS,
                    "source_bytes": TOTAL_BYTES,
                    "wal_bytes": 0,
                    "footprint_bytes": TOTAL_BYTES,
                }
            ],
        },
        "progress": {
            "acknowledged_source_bytes": shipped_bytes,
            "remaining_source_bytes": 0 if done else remaining,
            "acknowledged_records": 0,
            "remaining_records": 0,
            "pending_outbox_count": 0,
            "pending_outbox_bytes": 0,
            "blocked_source_count": blocked,
            "blocked_bytes": 0,
            "latest_block_kind": latest_block_kind,
            "providers": [
                {
                    "provider": "claude",
                    "unit": "bytes",
                    "inventory_source_count": SESSIONS,
                    "inventory_source_bytes": TOTAL_BYTES,
                    "tracked_source_count": SESSIONS,
                    "complete_source_count": shipped_sessions,
                    "observed_units": TOTAL_BYTES,
                    "acknowledged_units": shipped_bytes,
                    "remaining_units": 0 if done else remaining,
                    "exact_total": True,
                    "inventory_coverage_complete": True,
                }
            ],
        },
    }


def _row(device_id, received_at, hist, **extra):
    return {
        "device_id": device_id,
        "received_at": received_at.isoformat(),
        "version": "0.1.94",
        "ship_attempts_1h": 10,
        "ship_successes_1h": 10,
        "disk_free_bytes": 10**11,
        "raw_json": json.dumps({"history_import": hist, **extra.pop("raw", {})}),
        **extra,
    }


def _status(row, *, now, owner_id=1):
    (summary,), _ = machine_transport_health_from_catalog_rows([row], stale_after_seconds=3600)
    return import_status.machine_import_status(summary, machine_name="cinder", owner_id=owner_id)


@pytest.fixture
def pinned(monkeypatch):
    now = datetime(2026, 12, 6, 10, 0, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: now)
    return now


def test_rate_and_eta_come_from_successive_heartbeats(pinned):
    first = _status(_row("cinder", pinned - timedelta(minutes=3), history_import(shipped_bytes=GIB, shipped_sessions=3000)), now=pinned)
    assert first.state == "running"
    assert first.rate_bytes_per_second is None and first.eta_seconds is None  # one report is no rate
    assert first.sessions_found == SESSIONS and first.sessions_shipped == 3000

    # Two minutes later another 1.2 GiB is acknowledged: 10 MiB/s.
    second = _status(
        _row("cinder", pinned - timedelta(minutes=1), history_import(shipped_bytes=GIB + 1200 * 1024**2, shipped_sessions=4000)),
        now=pinned,
    )
    assert second.rate_bytes_per_second == pytest.approx(1200 * 1024**2 / 120, rel=0.01)
    assert second.bytes_remaining == TOTAL_BYTES - GIB - 1200 * 1024**2
    assert second.eta_seconds == pytest.approx(second.bytes_remaining / second.rate_bytes_per_second, abs=1)
    assert 0 < second.percent < 100
    assert second.sessions_shipped == 4000


def test_a_machine_that_stopped_reporting_is_waiting_not_stuck_or_broken(pinned):
    _status(_row("cinder", pinned - timedelta(hours=3, minutes=5), history_import(shipped_bytes=GIB, shipped_sessions=3000)), now=pinned)
    asleep = _status(_row("cinder", pinned - timedelta(hours=3), history_import(shipped_bytes=2 * GIB, shipped_sessions=6000)), now=pinned)
    assert asleep.state == "waiting_for_machine"
    assert asleep.rate_bytes_per_second is None and asleep.eta_seconds is None
    assert asleep.sessions_shipped == 6000  # what already arrived stays visible
    assert asleep.report_age_seconds >= 3 * 3600


def test_the_runtime_hosts_own_machine_that_stopped_reporting_is_not_asleep(pinned, monkeypatch):
    from zerg.services import machines_directory

    stopped = _status(_row("cinder", pinned - timedelta(hours=3), history_import(shipped_bytes=GIB, shipped_sessions=3000)), now=pinned)
    monkeypatch.setattr(machines_directory.socket, "gethostname", lambda: "laptop")
    assert import_status._name_a_stopped_runtime_host_machine(stopped).last_error is None
    # This host is cinder: it is serving, so it is awake and nothing runs its Machine Agent.
    monkeypatch.setattr(machines_directory.socket, "gethostname", lambda: "cinder.local")
    named = import_status._name_a_stopped_runtime_host_machine(stopped)
    assert (named.state, named.last_error) == ("waiting_for_machine", "sync_not_running")


def test_paused_blocked_and_backpressured_each_have_their_own_word(pinned):
    at = pinned - timedelta(seconds=30)
    assert _status(_row("a", at, history_import(state="paused", shipped_bytes=GIB)), now=pinned).state == "paused"
    assert _status(_row("b", at, history_import(state="backpressured", shipped_bytes=GIB)), now=pinned).state == "backpressured"
    blocked = _status(
        _row("c", at, history_import(state="blocked_source", shipped_bytes=GIB, latest_block_kind="source_unreadable", blocked=1)),
        now=pinned,
    )
    assert (blocked.state, blocked.last_error) == ("blocked", "source_unreadable")


def test_a_spent_import_budget_is_its_own_state_and_only_while_history_remains(pinned, monkeypatch):
    at = pinned - timedelta(seconds=30)
    (held,), _ = machine_transport_health_from_catalog_rows(
        [_row("a", at, history_import(state="paused", shipped_bytes=GIB))], stale_after_seconds=3600
    )
    limited = import_status.machine_import_status(held, machine_name="cinder", owner_id=1, budget_reached=True)
    assert limited.state == "limit_reached"
    assert limited.bytes_remaining and limited.bytes_remaining > 0
    assert limited.rate_bytes_per_second is None
    # Budget not spent: a paused import stays paused.
    assert _status(_row("b", at, history_import(state="paused", shipped_bytes=GIB)), now=pinned).state == "paused"
    # Nothing left on the machine: the import is current whatever the budget says.
    (done,), _ = machine_transport_health_from_catalog_rows(
        [_row("c", at, history_import(state="current", shipped_bytes=TOTAL_BYTES))], stale_after_seconds=3600
    )
    assert import_status.machine_import_status(done, machine_name="cinder", owner_id=1, budget_reached=True).state == "current"


def test_current_import_is_finished_and_carries_no_rate_or_error(pinned):
    done = _status(
        _row(
            "cinder", pinned - timedelta(seconds=30), history_import(state="current", shipped_bytes=TOTAL_BYTES, shipped_sessions=SESSIONS)
        ),
        now=pinned,
    )
    assert (done.state, done.eta_seconds, done.last_error) == ("current", None, None)
    assert done.percent == 100.0


def test_a_counter_that_goes_backwards_resets_the_rate(pinned):
    _status(_row("cinder", pinned - timedelta(minutes=4), history_import(shipped_bytes=2 * GIB)), now=pinned)
    reset = _status(_row("cinder", pinned - timedelta(minutes=2), history_import(shipped_bytes=GIB)), now=pinned)
    assert reset.rate_bytes_per_second is None


def test_import_status_route_for_a_new_owner_mid_import(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    now = datetime(2026, 12, 6, 10, 0, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: now)
    owner_id = live_catalog.create_user("new-user@import.test")
    headers = {"X-Agents-Token": live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")}

    empty = live_catalog_client.get("/agents/machines/import-status", headers=headers)
    assert empty.status_code == 200, empty.text
    assert empty.json()["active"] is False

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="cinder",
        received_at=now - timedelta(seconds=30),
        spool_pending=6375,
        ship_attempts_1h=10,
        ship_successes_1h=10,
        raw_json=json.dumps({"history_import": history_import(shipped_bytes=2 * GIB, shipped_sessions=5800)}),
    )
    body = live_catalog_client.get("/agents/machines/import-status", headers=headers).json()
    assert body["active"] is True
    (machine,) = body["machines"]
    assert machine["device_id"] == "cinder" and machine["state"] == "running"
    assert machine["sessions_found"] == SESSIONS and machine["sessions_shipped"] == 5800

    # The deploy and health checks must read a backfilling tenant as healthy.
    health = live_catalog_client.get(
        "/agents/machines/health", params={"device_id": "cinder", "stale_after_seconds": 3600}, headers=headers
    ).json()["machines"][0]
    assert health["status"] == "healthy"


def test_a_whole_import_from_first_report_through_sleep_to_done(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    """25,000 sessions: running with a rate, asleep overnight, resumed, finished."""
    clock = {"now": datetime(2026, 12, 6, 10, 0, 0, tzinfo=timezone.utc)}
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: clock["now"])
    owner_id = live_catalog.create_user("sim@import.test")
    headers = {"X-Agents-Token": live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")}

    def report(shipped_bytes, shipped_sessions, state="importing"):
        _apply_heartbeat(
            live_catalog,
            owner_id=owner_id,
            device_id="cinder",
            received_at=clock["now"],
            ship_attempts_1h=10,
            ship_successes_1h=10,
            raw_json=json.dumps(
                {
                    "history_import": history_import(
                        state=state,
                        shipped_bytes=shipped_bytes,
                        shipped_sessions=shipped_sessions,
                    )
                }
            ),
        )

    def read():
        body = live_catalog_client.get("/agents/machines/import-status", headers=headers).json()
        return body, body["machines"][0]

    shipped = 0
    percents, etas = [], []
    for step in range(1, 9):  # eight minutes of shipping at 12 MiB/s
        clock["now"] += timedelta(minutes=1)
        shipped += 720 * 1024**2
        report(shipped, int(SESSIONS * shipped / TOTAL_BYTES))
        _, machine = read()
        percents.append(machine["percent"])
        etas.append(machine["eta_seconds"])
    assert percents == sorted(percents) and percents[-1] > percents[0]
    assert etas[0] is None  # a single report has no rate yet
    assert etas[-1] and etas[-1] < 3 * 3600 and etas[1:] == sorted(etas[1:], reverse=True)
    assert machine["state"] == "running"
    shipped_before_sleep = machine["sessions_shipped"]

    # The lid closes. Nothing arrives for nine hours: waiting, not broken, nothing lost.
    clock["now"] += timedelta(hours=9)
    body, machine = read()
    assert body["active"] is True and machine["state"] == "waiting_for_machine"
    assert machine["sessions_shipped"] == shipped_before_sleep
    assert machine["eta_seconds"] is None

    # It wakes and carries on from where it stopped: no counter went backwards.
    clock["now"] += timedelta(minutes=1)
    report(shipped + 720 * 1024**2, int(SESSIONS * (shipped + 720 * 1024**2) / TOTAL_BYTES))
    _, machine = read()
    assert machine["state"] == "running" and machine["sessions_shipped"] > shipped_before_sleep

    clock["now"] += timedelta(minutes=1)
    report(TOTAL_BYTES, SESSIONS, state="current")
    body, machine = read()
    assert body["active"] is False and machine["state"] == "current" and machine["percent"] == 100.0


def test_drained_unknown_unit_import_resolves_to_current_and_never_exceeds_found(pinned):
    """An older engine pinned in state='importing' with zero remaining work and
    more historical epochs than current files on disk (e.g. rotated files plus
    multi-session SQLite DBs) must resolve to current and never report
    sessions_shipped > sessions_found."""
    at = pinned - timedelta(seconds=20)
    cinder_like = {
        "state": "importing",
        "inventory": {
            "schema_version": 1,
            "generation": 10,
            "content_sha256": "b" * 64,
            "observed_at": "2026-12-06T10:00:00Z",
            "scan_duration_ms": 500,
            "scan_error_count": 0,
            "source_count": 10_443,
            "source_bytes": 10_000,
            "wal_bytes": 0,
            "footprint_bytes": 10_000,
            "providers": [
                {"provider": "claude", "source_count": 8_503, "source_bytes": 7_000, "wal_bytes": 0, "footprint_bytes": 7_000},
                {"provider": "omp", "source_count": 1_939, "source_bytes": 2_000, "wal_bytes": 0, "footprint_bytes": 2_000},
                {"provider": "opencode", "source_count": 1, "source_bytes": 1_000, "wal_bytes": 0, "footprint_bytes": 1_000},
            ],
        },
        "progress": {
            "acknowledged_source_bytes": 7_000,
            "remaining_source_bytes": 0,
            "acknowledged_records": 1_837,
            "remaining_records": 0,
            "pending_outbox_count": 0,
            "pending_outbox_bytes": 0,
            "blocked_source_count": 0,
            "blocked_bytes": 0,
            "latest_block_kind": None,
            "providers": [
                {
                    "provider": "claude",
                    "unit": "bytes",
                    "inventory_source_count": 8_503,
                    "inventory_source_bytes": 7_000,
                    "tracked_source_count": 16_654,
                    "complete_source_count": 16_654,
                    "observed_units": 7_000,
                    "acknowledged_units": 7_000,
                    "remaining_units": 0,
                    "exact_total": True,
                    "inventory_coverage_complete": True,
                },
                {
                    "provider": "omp",
                    "unit": "unknown",
                    "inventory_source_count": 1_939,
                    "inventory_source_bytes": 2_000,
                    "tracked_source_count": 1_972,
                    "complete_source_count": 1_972,
                    "observed_units": 2_000,
                    "acknowledged_units": 2_000,
                    "remaining_units": 0,
                    "exact_total": False,
                    "inventory_coverage_complete": False,
                },
                {
                    "provider": "opencode",
                    "unit": "records",
                    "inventory_source_count": 1,
                    "inventory_source_bytes": 1_000,
                    "tracked_source_count": 1_837,
                    "complete_source_count": 1_837,
                    "observed_units": 1_837,
                    "acknowledged_units": 1_837,
                    "remaining_units": 0,
                    "exact_total": False,
                    "inventory_coverage_complete": True,
                },
            ],
        },
    }
    res = _status(_row("cinder", at, cinder_like), now=pinned)
    assert res.state == "current"
    assert res.sessions_shipped == 20_463
    assert res.sessions_found == 20_463
    assert res.sessions_shipped <= res.sessions_found
    assert res.percent == 100.0


def test_active_record_backfill_at_zero_bytes_remaining_caps_percent_below_100(pinned):
    """When byte providers reach 0 B remaining while SQLite record providers
    still have work left, state stays running and percent stays below 100."""
    at = pinned - timedelta(seconds=20)
    partial_records = {
        "state": "importing",
        "inventory": {
            "schema_version": 1,
            "generation": 1,
            "content_sha256": "c" * 64,
            "observed_at": "2026-12-06T10:00:00Z",
            "scan_duration_ms": 100,
            "scan_error_count": 0,
            "source_count": 11,
            "source_bytes": 5_000,
            "wal_bytes": 0,
            "footprint_bytes": 5_000,
            "providers": [
                {"provider": "claude", "source_count": 10, "source_bytes": 4_000, "wal_bytes": 0, "footprint_bytes": 4_000},
                {"provider": "cursor", "source_count": 1, "source_bytes": 1_000, "wal_bytes": 0, "footprint_bytes": 1_000},
            ],
        },
        "progress": {
            "acknowledged_source_bytes": 4_000,
            "remaining_source_bytes": 0,
            "acknowledged_records": 50,
            "remaining_records": 50,
            "pending_outbox_count": 0,
            "pending_outbox_bytes": 0,
            "blocked_source_count": 0,
            "blocked_bytes": 0,
            "latest_block_kind": None,
            "providers": [
                {
                    "provider": "claude",
                    "unit": "bytes",
                    "inventory_source_count": 10,
                    "inventory_source_bytes": 4_000,
                    "tracked_source_count": 10,
                    "complete_source_count": 10,
                    "observed_units": 4_000,
                    "acknowledged_units": 4_000,
                    "remaining_units": 0,
                    "exact_total": True,
                    "inventory_coverage_complete": True,
                },
                {
                    "provider": "cursor",
                    "unit": "records",
                    "inventory_source_count": 1,
                    "inventory_source_bytes": 1_000,
                    "tracked_source_count": 100,
                    "complete_source_count": 50,
                    "observed_units": 100,
                    "acknowledged_units": 50,
                    "remaining_units": 50,
                    "exact_total": False,
                    "inventory_coverage_complete": False,
                },
            ],
        },
    }
    res = _status(_row("cinder", at, partial_records), now=pinned)
    assert res.state == "running"
    assert res.bytes_remaining == 0
    assert res.percent == 99.9
    assert res.sessions_shipped == 60
    assert res.sessions_found == 110
