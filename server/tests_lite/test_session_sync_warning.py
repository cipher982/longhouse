"""Unit tests for session-level host transcript sync warnings."""

from __future__ import annotations

import json
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.services import storage_v2_workspace
from zerg.services.catalog_read_gateway import CatalogReadError


def _heartbeat_row(
    *,
    device_id: str = "cube-ws",
    received_at: datetime | None = None,
    is_offline: bool = False,
    raw_json: dict | None = None,
) -> dict:
    now = received_at or datetime.now(UTC)
    return {
        "device_id": device_id,
        "version": "0.1.85",
        "received_at": now.isoformat(),
        "is_offline": is_offline,
        "disk_free_bytes": 100 * 1024**3,
        "spool_pending": 0,
        "spool_dead": 0,
        "parse_errors_1h": 0,
        "ship_attempts_1h": 100,
        "ship_successes_1h": 0,
        "raw_json": json.dumps(raw_json or {}),
    }


def test_sync_warning_reports_broken_when_storage_v2_outbox_unreadable(monkeypatch):
    now = datetime.now(UTC)
    row = _heartbeat_row(
        received_at=now,
        raw_json={
            "shipping_progress": {
                "observed_at": now.isoformat(),
                "pending_work": True,
                "stalled": True,
                "seconds_without_progress": 2100,
            },
            "storage_v2_outbox": {
                "error": "disk I/O error",
                "blocked_source_count": 0,
                "unresolved_blocked_source_count": 0,
                "pending_count": 0,
            },
        },
    )
    monkeypatch.setattr(
        storage_v2_workspace,
        "machine_heartbeats",
        lambda **_kwargs: {"heartbeats": [row]},
    )

    warning = storage_v2_workspace._session_sync_warning(owner_id=1, device_id="cube-ws")

    assert warning is not None
    assert warning["status"] == "broken"
    assert warning["device_id"] == "cube-ws"
    assert "cube-ws" in str(warning["headline"])
    assert warning["detail"]


def test_sync_warning_reports_degraded_when_shipping_stalled(monkeypatch):
    now = datetime.now(UTC)
    row = _heartbeat_row(
        received_at=now,
        raw_json={
            "shipping_progress": {
                "observed_at": now.isoformat(),
                "pending_work": True,
                "stalled": True,
                "seconds_without_progress": 420,
            },
            "storage_v2_outbox": {
                "error": None,
                "blocked_source_count": 0,
                "unresolved_blocked_source_count": 0,
                "pending_count": 3,
            },
        },
    )
    monkeypatch.setattr(
        storage_v2_workspace,
        "machine_heartbeats",
        lambda **_kwargs: {"heartbeats": [row]},
    )

    warning = storage_v2_workspace._session_sync_warning(owner_id=1, device_id="cube-ws")

    assert warning is not None
    assert warning["status"] == "degraded"
    assert warning["device_id"] == "cube-ws"
    assert "stalled" in str(warning["headline"]).lower()


def test_sync_warning_is_none_when_healthy_offline_stale_or_catalog_unavailable(monkeypatch):
    now = datetime.now(UTC)

    healthy_row = _heartbeat_row(
        received_at=now,
        raw_json={
            "shipping_progress": {
                "observed_at": now.isoformat(),
                "pending_work": False,
                "stalled": False,
                "seconds_without_progress": 0,
            },
            "storage_v2_outbox": {
                "error": None,
                "blocked_source_count": 0,
                "unresolved_blocked_source_count": 0,
                "pending_count": 0,
            },
        },
    )
    healthy_row["ship_successes_1h"] = 100
    monkeypatch.setattr(
        storage_v2_workspace,
        "machine_heartbeats",
        lambda **_kwargs: {"heartbeats": [healthy_row]},
    )
    assert storage_v2_workspace._session_sync_warning(owner_id=1, device_id="cube-ws") is None

    offline_row = _heartbeat_row(
        received_at=now,
        is_offline=True,
        raw_json={"storage_v2_outbox": {"error": "disk I/O error"}},
    )
    monkeypatch.setattr(
        storage_v2_workspace,
        "machine_heartbeats",
        lambda **_kwargs: {"heartbeats": [offline_row]},
    )
    assert storage_v2_workspace._session_sync_warning(owner_id=1, device_id="cube-ws") is None

    stale_row = _heartbeat_row(
        received_at=now - timedelta(hours=2),
        raw_json={"storage_v2_outbox": {"error": "disk I/O error"}},
    )
    monkeypatch.setattr(
        storage_v2_workspace,
        "machine_heartbeats",
        lambda **_kwargs: {"heartbeats": [stale_row]},
    )
    assert storage_v2_workspace._session_sync_warning(owner_id=1, device_id="cube-ws") is None

    def _raise_catalog_error(**_kwargs):
        raise CatalogReadError(code="unavailable", message="down")

    monkeypatch.setattr(storage_v2_workspace, "machine_heartbeats", _raise_catalog_error)
    assert storage_v2_workspace._session_sync_warning(owner_id=1, device_id="cube-ws") is None

    # A single unrelated blocked source on the machine must not flag every healthy session.
    blocked_other_source_row = _heartbeat_row(
        received_at=now,
        raw_json={
            "shipping_progress": {
                "observed_at": now.isoformat(),
                "pending_work": False,
                "stalled": False,
                "seconds_without_progress": 0,
            },
            "storage_v2_outbox": {
                "error": None,
                "blocked_source_count": 1,
                "unresolved_blocked_source_count": 1,
                "pending_count": 0,
            },
        },
    )
    blocked_other_source_row["ship_successes_1h"] = 100
    monkeypatch.setattr(
        storage_v2_workspace,
        "machine_heartbeats",
        lambda **_kwargs: {"heartbeats": [blocked_other_source_row]},
    )
    assert storage_v2_workspace._session_sync_warning(owner_id=1, device_id="cube-ws") is None
