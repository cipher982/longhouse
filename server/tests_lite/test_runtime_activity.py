"""Tests for runtime idle-activity tracking exposed to trusted /api/health callers."""

from __future__ import annotations

import os

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.services.runtime_activity import begin_runtime_activity
from zerg.services.runtime_activity import end_runtime_activity
from zerg.services.runtime_activity import is_probe_path
from zerg.services.runtime_activity import reset_runtime_activity_for_tests
from zerg.services.runtime_activity import runtime_activity_snapshot


def test_probe_paths_never_reset_idle_timer():
    reset_runtime_activity_for_tests(now=100.0)
    assert is_probe_path("/api/health") is True
    assert is_probe_path("/api/health/") is True
    assert is_probe_path("/api/readyz") is True
    assert is_probe_path("/api/livez") is True
    assert is_probe_path("/metrics") is True
    assert is_probe_path("/api/internal/deployments/drain") is True
    # Background Machine Agent keepalives / idle control socket must not keep tenant awake
    assert is_probe_path("/api/agents/heartbeat") is True
    assert is_probe_path("/api/agents/presence") is True
    assert is_probe_path("/api/agents/machine-presence") is True
    assert is_probe_path("/api/agents/machine-presence/policy") is True
    assert is_probe_path("/api/agents/control/ws") is True
    assert is_probe_path("/api/users/me/client-presence") is True
    # Real interactive and transcript shipping endpoints MUST count as activity
    assert is_probe_path("/api/agents/storage/v2/envelopes") is False
    assert is_probe_path("/api/timeline/stream") is False
    assert is_probe_path("/api/sessions") is False

    for ignored in ("/api/health", "/api/agents/heartbeat", "/api/agents/control/ws"):
        tracked = begin_runtime_activity(ignored)
        assert tracked is False
        end_runtime_activity(tracked)
    snap = runtime_activity_snapshot(now=250.0)
    assert snap["active_requests"] == 0
    assert snap["idle_seconds"] == 150.0
    assert isinstance(snap["runtime_boot_id"], str) and snap["runtime_boot_id"]


def test_inflight_stream_keeps_idle_at_zero_until_closed():
    reset_runtime_activity_for_tests(now=100.0)
    tracked = begin_runtime_activity("/api/timeline/stream")
    assert tracked is True
    snap_active = runtime_activity_snapshot(now=500.0)
    assert snap_active["active_requests"] == 1
    assert snap_active["idle_seconds"] == 0.0

    end_runtime_activity(tracked)
    snap_after = runtime_activity_snapshot()
    assert snap_after["active_requests"] == 0
    assert snap_after["idle_seconds"] < 5.0


def test_write_runtime_activity_file_creates_valid_json(tmp_path):
    import json

    from zerg.services.runtime_activity import ACTIVITY_FILE_NAME
    from zerg.services.runtime_activity import write_runtime_activity_file

    reset_runtime_activity_for_tests()
    written = write_runtime_activity_file(tmp_path)
    assert written == tmp_path / ACTIVITY_FILE_NAME
    payload = json.loads(written.read_text(encoding="utf-8"))
    assert payload["active_requests"] == 0
    assert payload["idle_seconds"] >= 0.0
    assert payload["last_activity_unix"] > 0
    assert payload["updated_at_unix"] > 0
