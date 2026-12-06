"""The Machine Agent's update report reaches the machines summary intact."""

from __future__ import annotations

import json
import os
from datetime import datetime
from datetime import timezone
from types import SimpleNamespace

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import pytest

import zerg.services.agent_heartbeat_health as health
from zerg.services import machines_summary

NOW = datetime(2026, 12, 6, 12, 0, 0, tzinfo=timezone.utc)


def _row(update):
    payload = {} if update is None else {"update": update}
    return SimpleNamespace(
        device_id="cinder",
        received_at=NOW,
        version="0.1.93",
        last_ship_at=None,
        last_ship_attempt_at=None,
        last_ship_result=None,
        last_ship_latency_ms=None,
        last_ship_http_status=None,
        spool_pending=0,
        spool_dead=0,
        parse_errors_1h=0,
        ship_attempts_1h=1,
        ship_successes_1h=1,
        ship_rate_limited_1h=0,
        ship_server_errors_1h=0,
        ship_payload_rejections_1h=0,
        ship_payload_too_large_1h=0,
        ship_retryable_client_errors_1h=0,
        ship_connect_errors_1h=0,
        ship_latency_p50_ms_1h=None,
        ship_latency_p95_ms_1h=None,
        disk_free_bytes=100,
        is_offline=False,
        raw_json=json.dumps(payload),
    )


def _sync(update):
    summary = health.build_machine_transport_health_summary(_row(update), stale_after_seconds=3600, now=NOW)
    return machines_summary._sync(summary)


def test_an_engine_that_predates_update_checks_reports_no_update():
    assert _sync(None).update is None


@pytest.mark.parametrize(
    ("report", "state"),
    [
        ({"installed_version": "0.1.93", "latest_version": "0.1.94", "update_available": True, "policy": "apply"}, "available"),
        ({"installed_version": "0.1.94", "latest_version": "0.1.94", "update_available": False, "policy": "apply"}, "current"),
        ({"installed_version": "0.1.93", "policy": "apply", "last_error": "timeout"}, "unknown"),
        (
            {
                "installed_version": "0.1.93",
                "latest_version": "0.1.94",
                "update_available": True,
                "restart_required": True,
                "staged_version": "0.1.94",
                "apply_blocked_reason": "restart_waiting_for_idle",
            },
            "restart_pending",
        ),
    ],
)
def test_update_state_words(report, state):
    update = _sync(report).update
    assert update is not None
    assert update.state == state


def test_update_carries_policy_and_blocked_reason():
    update = _sync(
        {
            "installed_version": "0.1.93",
            "latest_version": "0.1.94",
            "update_available": True,
            "policy": "notify",
            "apply_blocked_reason": "macos_app_installed",
            "pinned_version": "",
        }
    ).update
    assert (update.policy, update.blocked_reason, update.latest_version, update.pinned_version) == (
        "notify",
        "macos_app_installed",
        "0.1.94",
        None,
    )
