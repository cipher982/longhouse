"""Tests for the machine-facing heartbeat health summary endpoint."""

from __future__ import annotations

import json
import os
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace

from cryptography.fernet import Fernet
from sqlalchemy.orm import sessionmaker

os.environ.setdefault("DATABASE_URL", "sqlite://")

os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

import pytest

import zerg.services.agent_heartbeat_health as machine_health_service
from tests_lite.live_catalog_harness import apply_heartbeat as _apply_heartbeat
from tests_lite.live_catalog_harness import live_catalog  # noqa: F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: F401
from zerg.database import make_engine
from zerg.models.live_store import LiveBase
from zerg.models.live_store import LiveHeartbeatStamp
from zerg.routers.agents_machines import archive_backlog_control_command_type
from zerg.schemas.machines import ArchiveBacklogControlRequest


@pytest.fixture(autouse=True)
def _restore_api_app_dependency_overrides():
    """An override installed here must not outlive this test.

    ``api_app`` is a process-global, so an override left behind keeps
    answering for every later test in the run. This file used to leave
    ``verify_agents_token`` returning device ``usage-stats``, and an unrelated
    storage-v2 test several hundred tests later failed with
    ``identity_mismatch``. Nothing catches that until an edit elsewhere
    reorders the suite, so each test puts back what it found.
    """

    from zerg.main import api_app

    saved = dict(api_app.dependency_overrides)
    try:
        yield
    finally:
        api_app.dependency_overrides.clear()
        api_app.dependency_overrides.update(saved)


# One machine's archive backlog, read by the archive-backlog route out of the
# archived heartbeat and by the health route out of the catalog heartbeat.
ARCHIVE_BACKLOG_FIXTURE = {
    "state": "pending",
    "mode": "trickle",
    "pending_ranges": 6375,
    "pending_paths": 6374,
    "pending_sessions": 6306,
    "pending_bytes": 16_699_227_012,
    "dead_ranges": 0,
    "dead_bytes": 0,
}


def test_archive_control_requires_lease_aware_engine_to_start_work():
    assert archive_backlog_control_command_type("paused") == "archive.backlog_control"
    assert archive_backlog_control_command_type("trickle") == "archive.backlog_control.v2"
    assert archive_backlog_control_command_type("drain") == "archive.backlog_control.v2"
    request = ArchiveBacklogControlRequest(mode="drain")
    assert archive_backlog_control_command_type(request.mode) == "archive.backlog_control.v2"


def test_machine_action_ids_cover_local_health_reason_aliases():
    reasons = [
        "spool_dead_letters",
        "storage_v2_sources_unresolved",
        "disk_critically_low",
        "managed_launch_recovery_exhausted",
    ]

    assert machine_health_service.suggested_action_ids_for_machine_reasons(reasons) == (
        "inspect_shipping",
        "inspect_storage_source",
        "free_disk_space",
        "inspect_managed_session",
    )


def test_machine_action_ids_match_local_orphan_bridge_action():
    assert machine_health_service.suggested_action_ids_for_machine_reasons(["orphaned_managed_bridge"]) == ("stop_managed_bridge",)


def test_hosted_machine_health_projects_storage_and_managed_recovery_facts():
    pinned_now = datetime(2026, 8, 4, 4, 30, 0, tzinfo=timezone.utc)
    row = SimpleNamespace(
        device_id="cinder",
        received_at=pinned_now,
        version="0.1.33-dev",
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
        raw_json=json.dumps(
            {
                "storage_v2_outbox": {
                    "blocked_source_count": 2,
                    "unresolved_blocked_source_count": 1,
                },
                "managed_launch_recovery": {
                    "exhausted_count": 1,
                    "active_count": 0,
                    "scan_error": False,
                },
            }
        ),
    )

    summary = machine_health_service.build_machine_transport_health_summary(
        row,
        stale_after_seconds=3600,
        now=pinned_now,
    )

    assert summary.status == "broken"
    assert "storage_v2_sources_unresolved" in summary.reasons
    assert "managed_launch_recovery_exhausted" in summary.reasons
    assert summary.suggested_action_ids == (
        "inspect_storage_source",
        "inspect_managed_session",
    )


def test_hosted_machine_health_keeps_malformed_storage_counts_degraded():
    facts = machine_health_service._local_health_facts_from_heartbeat(
        SimpleNamespace(
            raw_json=json.dumps(
                {
                    "storage_v2_outbox": {
                        "blocked_source_count": 2.0,
                        "unresolved_blocked_source_count": 0,
                    }
                }
            )
        )
    )

    assert facts["reasons"] == ("storage_v2_sources_proof_unknown",)
    assert facts["broken_reasons"] == ()
    assert facts["degraded_reasons"] == ("storage_v2_sources_proof_unknown",)


def test_hosted_machine_health_fails_closed_on_malformed_managed_recovery():
    for payload in (
        {"managed_launch_recovery": {}},
        {"managed_launch_recovery": {"active_count": 0}},
        {"managed_launch_recovery": {"active_count": "0"}},
        {"managed_launch_recovery": []},
    ):
        facts = machine_health_service._local_health_facts_from_heartbeat(SimpleNamespace(raw_json=json.dumps(payload)))

        assert facts["reasons"] == ("managed_launch_recovery_unreadable",)
        assert facts["broken_reasons"] == ("managed_launch_recovery_unreadable",)
        assert facts["degraded_reasons"] == ()


def test_hosted_machine_health_surfaces_unreadable_storage_outbox():
    facts = machine_health_service._local_health_facts_from_heartbeat(
        SimpleNamespace(raw_json=json.dumps({"storage_v2_outbox": {"error": "database locked"}}))
    )

    assert facts["reasons"] == ("storage_v2_outbox_unreadable",)
    assert facts["broken_reasons"] == ("storage_v2_outbox_unreadable",)
    assert facts["degraded_reasons"] == ()


def test_hosted_machine_health_surfaces_null_storage_outbox():
    facts = machine_health_service._local_health_facts_from_heartbeat(SimpleNamespace(raw_json=json.dumps({"storage_v2_outbox": None})))

    assert facts["reasons"] == ("storage_v2_outbox_unreadable",)
    assert facts["broken_reasons"] == ("storage_v2_outbox_unreadable",)
    assert facts["degraded_reasons"] == ()


def test_hosted_machine_health_surfaces_non_string_storage_outbox_error():
    facts = machine_health_service._local_health_facts_from_heartbeat(
        SimpleNamespace(raw_json=json.dumps({"storage_v2_outbox": {"error": False}}))
    )

    assert facts["reasons"] == ("storage_v2_outbox_unreadable",)
    assert facts["broken_reasons"] == ("storage_v2_outbox_unreadable",)
    assert facts["degraded_reasons"] == ()


def test_machine_health_surfaces_explicit_archive_pause_without_backlog():
    pinned_now = datetime(2026, 8, 4, 4, 30, 0, tzinfo=timezone.utc)
    row = SimpleNamespace(
        device_id="cinder",
        received_at=pinned_now,
        version="0.1.33-dev",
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
        raw_json=json.dumps(
            {
                "archive_backlog": {
                    "state": "complete",
                    "mode": "paused",
                    "pending_ranges": 0,
                    "pending_bytes": 0,
                    "dead_ranges": 0,
                    "dead_bytes": 0,
                },
                "shipping_progress": {
                    "pending_work": False,
                    "stalled": False,
                    "seconds_without_progress": 0,
                    "observed_at": pinned_now.isoformat(),
                },
            }
        ),
    )

    summary = machine_health_service.build_machine_transport_health_summary(
        row,
        stale_after_seconds=3600,
        now=pinned_now,
    )

    assert summary.status == "degraded"
    assert summary.status_reason == "archive_repair_paused"
    assert summary.reasons == ("archive_repair_paused",)
    assert summary.suggested_action_ids == ("inspect_archive",)


def test_machine_health_prioritizes_dead_letters_over_archive_pause():
    pinned_now = datetime(2026, 8, 4, 4, 30, 0, tzinfo=timezone.utc)
    row = SimpleNamespace(
        device_id="cinder",
        received_at=pinned_now,
        version="0.1.33-dev",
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
        raw_json=json.dumps(
            {
                "archive_backlog": {
                    "state": "dead_lettered",
                    "mode": "paused",
                    "pending_ranges": 0,
                    "pending_bytes": 0,
                    "dead_ranges": 2,
                    "dead_bytes": 4096,
                },
                "shipping_progress": {
                    "pending_work": False,
                    "stalled": False,
                    "seconds_without_progress": 0,
                    "observed_at": pinned_now.isoformat(),
                },
            }
        ),
    )

    summary = machine_health_service.build_machine_transport_health_summary(
        row,
        stale_after_seconds=3600,
        now=pinned_now,
    )

    assert summary.status_reason == "archive_dead_lettered"
    assert summary.reasons == ("archive_dead_lettered", "archive_repair_paused")


def _make_live_db(tmp_path):
    db_path = tmp_path / "test_live_machine_health.db"
    engine = make_engine(f"sqlite:///{db_path}")
    LiveBase.metadata.create_all(bind=engine)
    return sessionmaker(bind=engine)


def test_machine_health_service_reads_bounded_live_heartbeat_stamps(tmp_path, monkeypatch):
    SessionLocal = _make_live_db(tmp_path)
    pinned_now = datetime(2026, 7, 21, 7, 10, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    history_import = {
        "state": "inventory_ready",
        "inventory": {
            "schema_version": 1,
            "generation": 1,
            "content_sha256": "0" * 64,
            "observed_at": "2026-07-21T07:09:00Z",
            "scan_duration_ms": 724,
            "scan_error_count": 0,
            "source_count": 9947,
            "source_bytes": 24082968586,
            "wal_bytes": 66593864,
            "footprint_bytes": 24149562450,
            "providers": [
                {
                    "provider": "codex",
                    "source_count": 9947,
                    "source_bytes": 24082968586,
                    "wal_bytes": 66593864,
                    "footprint_bytes": 24149562450,
                }
            ],
        },
    }
    with SessionLocal() as db:
        db.add(
            LiveHeartbeatStamp(
                device_id="cinder",
                received_at=pinned_now - timedelta(minutes=1),
                version="0.1.28-dev+498e06c4",
                ship_attempts_1h=4,
                ship_successes_1h=4,
                disk_free_bytes=100,
                raw_json=json.dumps({"history_import": history_import}),
            )
        )
        db.commit()
        summaries, total = machine_health_service.list_machine_transport_health(
            db,
            heartbeat_model=LiveHeartbeatStamp,
            stale_after_seconds=3600,
        )

    assert total == 1
    assert summaries[0].device_id == "cinder"
    assert summaries[0].history_import.state == "inventory_ready"
    assert summaries[0].history_import.inventory is not None
    assert summaries[0].history_import.inventory.source_count == 9947

    catalog_summaries, catalog_total = machine_health_service.machine_transport_health_from_catalog_rows(
        [
            {
                "device_id": "cinder",
                "received_at": (pinned_now - timedelta(minutes=1)).isoformat(),
                "version": "0.1.28-dev+498e06c4",
                "ship_attempts_1h": 4,
                "ship_successes_1h": 4,
                "disk_free_bytes": 100,
                "raw_json": json.dumps({"history_import": history_import}),
            }
        ],
        stale_after_seconds=3600,
    )
    assert catalog_total == 1
    assert catalog_summaries[0].history_import.inventory is not None
    assert catalog_summaries[0].history_import.inventory.footprint_bytes == 24149562450


def _enroll(live_catalog, *device_ids: str) -> tuple[int, dict[str, str]]:
    """Own the machines, and hold the device token the route authenticates with.

    A heartbeat is only visible to its owner through an unrevoked enrollment,
    so every device the health route should list has to be enrolled first.
    """

    owner_id = live_catalog.create_user("owner@machine-health.test")
    headers: dict[str, str] = {}
    for device_id in device_ids:
        token = live_catalog.create_device_token(owner_id=owner_id, device_id=device_id)
        headers = headers or {"X-Agents-Token": token}
    return owner_id, headers


def test_machine_health_route_returns_latest_row_per_device_and_sorts_by_state(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 4, 23, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "broken-machine", "degraded-machine", "healthy-machine")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="broken-machine",
        received_at=pinned_now - timedelta(minutes=20),
        version="0.5.0",
        ship_attempts_1h=1,
        ship_successes_1h=1,
    )
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="broken-machine",
        received_at=pinned_now - timedelta(minutes=1),
        last_ship_attempt_at=(pinned_now - timedelta(minutes=1)).isoformat(),
        last_ship_result="connect_error",
        last_ship_latency_ms=220,
        spool_pending=3,
        spool_dead=2,
        ship_attempts_1h=5,
        ship_successes_1h=3,
        ship_connect_errors_1h=1,
        ship_latency_p50_ms_1h=120,
        ship_latency_p95_ms_1h=220,
    )
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="degraded-machine",
        received_at=pinned_now - timedelta(minutes=2),
        ship_attempts_1h=4,
        ship_successes_1h=2,
        ship_server_errors_1h=2,
        raw_json=json.dumps(
            {
                "ship_attempts_10m": 3,
                "ship_connect_errors_10m": 3,
            }
        ),
    )
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="healthy-machine",
        received_at=pinned_now - timedelta(minutes=3),
        ship_attempts_1h=4,
        ship_successes_1h=4,
    )

    response = live_catalog_client.get(
        "/agents/machines/health",
        params={"stale_after_seconds": 3600, "limit": 2},
        headers=headers,
    )
    assert response.status_code == 200, response.text

    payload = response.json()
    assert payload["total"] == 3
    assert [item["device_id"] for item in payload["machines"]] == [
        "broken-machine",
        "degraded-machine",
    ]

    dead_lettered = payload["machines"][0]
    assert dead_lettered["version"] == "0.6.0"
    assert dead_lettered["status"] == "degraded"
    assert dead_lettered["status_reason"] == "spool_dead"
    assert dead_lettered["status_summary"] == "2 dead-letter archive range(s) need attention."
    assert dead_lettered["heartbeat_age_seconds"] == 60
    assert dead_lettered["ship_success_rate_1h"] == 0.6
    assert dead_lettered["spool_dead"] == 2
    assert dead_lettered["reasons"] == ["spool_dead"]
    assert dead_lettered["last_ship_attempt_at"] == "2026-04-23T20:14:00Z"

    degraded = payload["machines"][1]
    assert degraded["status"] == "degraded"
    assert degraded["status_reason"] == "connect_errors"
    assert degraded["heartbeat_age_seconds"] == 120

    filtered = live_catalog_client.get(
        "/agents/machines/health",
        params={"status": "broken", "stale_after_seconds": 3600},
        headers=headers,
    )
    assert filtered.status_code == 200, filtered.text
    filtered_payload = filtered.json()
    assert filtered_payload["total"] == 0
    assert filtered_payload["machines"] == []


def test_machine_health_route_projects_resource_usage_and_ignores_malformed_values(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 6, 2, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "with-resource-usage", "without-resource-usage", "malformed-resource-usage")
    resource_usage = {
        "window_seconds": 600,
        "sampled_at": "2026-06-02T20:15:00Z",
        "engine": {
            "pid": 123,
            "cpu_percent": 12.5,
            "disk_write_bytes_per_sec": 41000,
            "wakeups_per_sec": 30.0,
            "phys_footprint_bytes": 51200000,
        },
        "desktop_app": {
            "pid": 456,
            "cpu_percent": 1.8,
            "disk_write_bytes_per_sec": 120,
            "wakeups_per_sec": 4.0,
            "phys_footprint_bytes": 90000000,
        },
    }
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="with-resource-usage",
        received_at=pinned_now - timedelta(seconds=30),
        raw_json=json.dumps({"resource_usage": resource_usage}),
    )
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="without-resource-usage",
        received_at=pinned_now - timedelta(seconds=30),
    )
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="malformed-resource-usage",
        received_at=pinned_now - timedelta(seconds=30),
        raw_json=json.dumps({"resource_usage": {"window_seconds": "invalid", "engine": "not a process"}}),
    )

    response = live_catalog_client.get(
        "/agents/machines/health",
        params={"stale_after_seconds": 3600},
        headers=headers,
    )

    assert response.status_code == 200, response.text
    machines = {item["device_id"]: item for item in response.json()["machines"]}
    assert machines["with-resource-usage"]["resource_usage"] == resource_usage
    assert machines["without-resource-usage"]["resource_usage"] is None
    assert machines["malformed-resource-usage"]["resource_usage"] is None


def test_machine_health_route_keeps_single_transient_connect_error_healthy(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 4, 23, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "mostly-healthy-machine")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="mostly-healthy-machine",
        received_at=pinned_now - timedelta(minutes=1),
        ship_attempts_1h=65,
        ship_successes_1h=64,
        ship_connect_errors_1h=1,
        ship_latency_p50_ms_1h=320,
        ship_latency_p95_ms_1h=3400,
    )

    response = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": "mostly-healthy-machine", "stale_after_seconds": 3600},
        headers=headers,
    )
    assert response.status_code == 200, response.text

    payload = response.json()
    assert payload["total"] == 1
    machine = payload["machines"][0]
    assert machine["status"] == "healthy"
    assert machine["status_reason"] == "healthy"
    assert machine["status_summary"] == "Shipping healthy."
    assert machine["ship_connect_errors_1h"] == 1
    assert machine["reasons"] == []


def test_machine_archive_backlog_route_returns_latest_heartbeat_archive_state(live_catalog, live_catalog_client, monkeypatch):
    """The archive-backlog route projects the same catalog heartbeat as /health."""

    pinned_now = datetime(2026, 6, 2, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "cinder")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="cinder",
        received_at=pinned_now - timedelta(seconds=30),
        spool_pending=6375,
        ship_attempts_1h=10,
        ship_successes_1h=10,
        raw_json=json.dumps({"archive_backlog": ARCHIVE_BACKLOG_FIXTURE}),
    )

    response = live_catalog_client.get("/agents/machines/cinder/archive-backlog", headers=headers)

    assert response.status_code == 200, response.text
    payload = response.json()
    assert payload["device_id"] == "cinder"
    assert payload["archive_repair"]["state"] == "pending"
    assert payload["archive_repair"]["pending_ranges"] == 6375
    assert payload["archive_repair"]["pending_bytes"] == 16_699_227_012


def test_machine_health_route_projects_archive_backlog_and_history_import(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 6, 2, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "cinder")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="cinder",
        received_at=pinned_now - timedelta(seconds=30),
        spool_pending=6375,
        ship_attempts_1h=10,
        ship_successes_1h=10,
        raw_json=json.dumps(
            {
                "archive_backlog": ARCHIVE_BACKLOG_FIXTURE,
                "history_import": {
                    "state": "inventory_ready",
                    "inventory": {
                        "schema_version": 1,
                        "generation": 3,
                        "content_sha256": "b" * 64,
                        "observed_at": "2026-06-02T20:14:29Z",
                        "scan_duration_ms": 32,
                        "scan_error_count": 0,
                        "source_count": 3,
                        "source_bytes": 4000,
                        "wal_bytes": 96,
                        "footprint_bytes": 4096,
                        "providers": [
                            {
                                "provider": "codex",
                                "source_count": 3,
                                "source_bytes": 4000,
                                "wal_bytes": 96,
                                "footprint_bytes": 4096,
                                "oldest_modified_at_ms": 10,
                                "newest_modified_at_ms": 20,
                            }
                        ],
                    },
                },
            }
        ),
    )

    health = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": "cinder", "stale_after_seconds": 3600},
        headers=headers,
    )
    assert health.status_code == 200, health.text
    machine = health.json()["machines"][0]
    assert machine["status"] == "healthy"
    assert machine["status_reason"] == "healthy"
    assert machine["archive_repair"]["pending_ranges"] == 6375
    assert machine["history_import"]["state"] == "inventory_ready"
    assert machine["history_import"]["inventory"]["source_count"] == 3
    assert machine["history_import"]["inventory"]["footprint_bytes"] == 4096


def test_machine_health_route_degrades_dead_archive_bytes_from_heartbeat_archive_state(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 6, 2, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "archive-dead-machine")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="archive-dead-machine",
        received_at=pinned_now - timedelta(seconds=30),
        ship_attempts_1h=10,
        ship_successes_1h=10,
        raw_json=json.dumps(
            {
                "archive_backlog": {
                    "state": "draining",
                    "mode": "drain",
                    "pending_ranges": 0,
                    "pending_bytes": 0,
                    "dead_ranges": 0,
                    "dead_bytes": 62_675,
                }
            }
        ),
    )

    response = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": "archive-dead-machine", "stale_after_seconds": 3600},
        headers=headers,
    )
    assert response.status_code == 200, response.text

    payload = response.json()
    assert payload["total"] == 1
    machine = payload["machines"][0]
    assert machine["status"] == "degraded"
    assert machine["status_reason"] == "archive_dead_lettered"
    assert machine["status_summary"] == "62675 dead-letter archive byte(s) need attention."
    assert machine["spool_dead"] == 0
    assert machine["archive_repair"]["dead_ranges"] == 0
    assert machine["archive_repair"]["dead_bytes"] == 62_675
    assert machine["reasons"] == ["archive_dead_lettered"]


def test_machine_health_route_marks_transport_error_burst_degraded(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 4, 23, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "bursty-machine")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="bursty-machine",
        received_at=pinned_now - timedelta(minutes=1),
        ship_attempts_1h=20,
        ship_successes_1h=18,
        ship_connect_errors_1h=2,
        ship_latency_p50_ms_1h=320,
        ship_latency_p95_ms_1h=3400,
        last_ship_result="connect_error",
        raw_json=json.dumps(
            {
                "ship_attempts_10m": 2,
                "ship_connect_errors_10m": 2,
                "last_ship_result": "connect_error",
                "last_ship_error_kind": "connection_refused",
                "last_ship_error_message": "connection refused",
            }
        ),
    )

    response = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": "bursty-machine", "stale_after_seconds": 3600},
        headers=headers,
    )
    assert response.status_code == 200, response.text

    payload = response.json()
    assert payload["total"] == 1
    machine = payload["machines"][0]
    assert machine["status"] == "degraded"
    assert machine["status_reason"] == "connect_errors"
    assert machine["status_summary"] == "2 ship connect error(s) in the last 10 minutes. Last error: connection_refused."
    assert machine["ship_connect_errors_1h"] == 2
    assert machine["last_ship_error_kind"] == "connection_refused"
    assert machine["last_ship_error_message"] == "connection refused"
    assert machine["reasons"] == ["connect_errors"]


def test_machine_health_route_uses_active_transport_window_from_raw_json(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 4, 23, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "recovered-machine")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="recovered-machine",
        received_at=pinned_now - timedelta(minutes=1),
        ship_attempts_1h=32,
        ship_successes_1h=20,
        ship_connect_errors_1h=12,
        ship_latency_p50_ms_1h=320,
        ship_latency_p95_ms_1h=3400,
        last_ship_result="ok",
        raw_json=json.dumps(
            {
                "ship_attempts_10m": 4,
                "ship_successes_10m": 4,
                "ship_connect_errors_10m": 0,
                "last_ship_result": "ok",
                "shipping_progress": {
                    "pending_work": False,
                    "stalled": False,
                    "seconds_without_progress": 0,
                    "observed_at": (pinned_now - timedelta(minutes=1)).isoformat(),
                },
            }
        ),
    )

    response = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": "recovered-machine", "stale_after_seconds": 3600},
        headers=headers,
    )
    assert response.status_code == 200, response.text

    payload = response.json()
    assert payload["total"] == 1
    machine = payload["machines"][0]
    assert machine["status"] == "healthy"
    assert machine["status_reason"] == "healthy"
    assert machine["status_summary"] == "Shipping healthy."
    assert machine["ship_connect_errors_1h"] == 12
    assert machine["ship_attempts_10m"] == 4
    assert machine["ship_successes_10m"] == 4
    assert machine["ship_connect_errors_10m"] == 0
    assert machine["reasons"] == []


def test_machine_health_route_filters_by_device_and_marks_stale_rows_offline(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 4, 23, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "sleepy-machine", "offline-machine")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="sleepy-machine",
        received_at=pinned_now - timedelta(minutes=20),
    )
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="offline-machine",
        received_at=pinned_now - timedelta(minutes=1),
        is_offline=1,
    )

    response = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": "sleepy-machine", "stale_after_seconds": 600},
        headers=headers,
    )
    assert response.status_code == 200, response.text

    payload = response.json()
    assert payload["total"] == 1
    machine = payload["machines"][0]
    assert machine["device_id"] == "sleepy-machine"
    assert machine["status"] == "offline"
    assert machine["status_reason"] == "heartbeat_stale"
    assert machine["is_stale"] is True
    assert machine["heartbeat_age_seconds"] == 1200

    offline = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": "offline-machine", "stale_after_seconds": 600},
        headers=headers,
    )
    assert offline.status_code == 200, offline.text
    offline_machine = offline.json()["machines"][0]
    assert offline_machine["status"] == "offline"
    assert offline_machine["status_reason"] == "reported_offline"
    assert offline_machine["is_offline"] is True
    assert offline_machine["suggested_action_ids"] == ["inspect_transport"]


def test_machine_health_route_lets_stale_heartbeat_outrank_dead_archive_ranges(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 4, 23, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "stale-broken-machine")

    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="stale-broken-machine",
        received_at=pinned_now - timedelta(minutes=20),
        spool_dead=1,
    )

    response = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": "stale-broken-machine", "stale_after_seconds": 600},
        headers=headers,
    )
    assert response.status_code == 200, response.text

    payload = response.json()
    assert payload["total"] == 1
    machine = payload["machines"][0]
    assert machine["status"] == "offline"
    assert machine["status_reason"] == "heartbeat_stale"
    assert machine["is_stale"] is True
    assert machine["reasons"] == ["heartbeat_stale", "spool_dead"]


def test_machine_health_prioritizes_unknown_before_healthy_when_limited(live_catalog, live_catalog_client, monkeypatch):
    pinned_now = datetime(2026, 9, 11, 20, 15, 0, tzinfo=timezone.utc)
    monkeypatch.setattr(machine_health_service, "utc_now", lambda: pinned_now)
    owner_id, headers = _enroll(live_catalog, "healthy-machine", "unknown-machine")
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="healthy-machine",
        received_at=pinned_now,
    )
    _apply_heartbeat(
        live_catalog,
        owner_id=owner_id,
        device_id="unknown-machine",
        received_at=pinned_now - timedelta(seconds=1),
        raw_json=json.dumps({"shipping_progress": None}),
    )

    response = live_catalog_client.get("/agents/machines/health", params={"limit": 1}, headers=headers)

    assert response.status_code == 200, response.text
    payload = response.json()
    assert payload["total"] == 2
    assert [(machine["device_id"], machine["status"]) for machine in payload["machines"]] == [("unknown-machine", "unknown")]


def _skipped_record_heartbeat(received_at: datetime, skipped_at: datetime) -> SimpleNamespace:
    return SimpleNamespace(
        received_at=received_at,
        raw_json=json.dumps(
            {
                "storage_v2_outbox": {
                    "blocked_source_count": 0,
                    "reconciling_blocked_source_count": 0,
                    "unresolved_blocked_source_count": 0,
                    "skipped_record_count": 1,
                    "skipped_record_bytes": 40 * 1024 * 1024,
                    "latest_skipped_record_at": skipped_at.isoformat(),
                    "latest_skipped_record_path": "/tmp/transcript.jsonl",
                }
            }
        ),
    )


def test_hosted_machine_health_reports_a_recent_skipped_transcript_record_as_degraded():
    pinned_now = datetime(2026, 12, 7, 12, 0, 0, tzinfo=timezone.utc)
    facts = machine_health_service._local_health_facts_from_heartbeat(
        _skipped_record_heartbeat(pinned_now, pinned_now - timedelta(hours=2))
    )

    assert facts["reasons"] == ("transcript_records_skipped",)
    assert facts["broken_reasons"] == ()
    assert facts["degraded_reasons"] == ("transcript_records_skipped",)
    assert machine_health_service.suggested_action_ids_for_machine_reasons(facts["reasons"]) == ("inspect_shipping",)
    status = machine_health_service._overlay_local_health_status("healthy", "healthy", "ok", local_facts=facts)
    assert status == (
        "degraded",
        "transcript_records_skipped",
        "A transcript record too large to sync was skipped. The rest of the session synced.",
    )


def test_hosted_machine_health_lets_an_old_skipped_transcript_record_go():
    pinned_now = datetime(2026, 12, 7, 12, 0, 0, tzinfo=timezone.utc)
    facts = machine_health_service._local_health_facts_from_heartbeat(_skipped_record_heartbeat(pinned_now, pinned_now - timedelta(days=8)))

    assert facts["reasons"] == ()
