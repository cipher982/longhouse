"""Tests for god-view Prometheus gauge refresh.

These assert the refresh helpers mirror current operational state into the
gauges the observability stack scrapes. They skip cleanly when
``prometheus_client`` is not installed (the gauges are no-ops there).
"""

from __future__ import annotations

import os
from datetime import datetime
from datetime import timedelta
from datetime import timezone

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

prometheus_client = pytest.importorskip("prometheus_client")

from zerg import metrics  # noqa: E402
from zerg.database import initialize_live_database  # noqa: E402
from zerg.database import make_live_engine  # noqa: E402
from zerg.database import make_sessionmaker  # noqa: E402
from zerg.models.live_store import LiveArchiveOutbox  # noqa: E402
from zerg.models.live_store import LiveHeartbeatStamp  # noqa: E402
from zerg.models.live_store import LiveSession as LiveSessionRow  # noqa: E402


def _gauge_value(gauge, **labels) -> float | None:
    """Read a gauge child value from the prometheus registry."""
    for metric in gauge.collect():
        for sample in metric.samples:
            if all(sample.labels.get(k) == v for k, v in labels.items()):
                return sample.value
    return None


def test_device_gauges_use_live_heartbeat_stamps_in_catalog_mode(tmp_path, monkeypatch):
    engine = make_live_engine(f"sqlite:///{tmp_path / 'live-heartbeats.db'}")
    initialize_live_database(engine)
    factory = make_sessionmaker(engine)
    now = datetime.now(timezone.utc)
    with factory() as db:
        db.add(
            LiveHeartbeatStamp(
                device_id="catalog-device",
                received_at=now,
                spool_pending=7,
                spool_dead=1,
                parse_errors_1h=2,
                disk_free_bytes=8192,
                is_offline=0,
            )
        )
        db.commit()

    monkeypatch.setattr("zerg.database.get_live_session_factory", lambda: factory)

    import zerg.services.godview_metrics as godview

    godview.refresh_device_gauges()

    assert _gauge_value(metrics.device_spool_pending, device="catalog-device") == 7.0


def test_catalog_writer_stats_reach_the_registry_as_histograms_and_gauges(monkeypatch):
    from prometheus_client import REGISTRY

    import zerg.services.godview_metrics as godview
    from zerg.speed import catalogd_stats
    from zerg.speed.buckets import LATENCY_BUCKETS_SECONDS

    counts = [0] * (len(LATENCY_BUCKETS_SECONDS) + 1)
    counts[3] = 4  # four writes waited between 1.69 ms and 2.2 ms
    stats = {
        "runtime_boot_id": "boot-1",
        "writer": {
            "depth": 2,
            "peak_depth": 9,
            "active_age_ms": 12.5,
            "accepting": True,
            "rejected_busy": 3,
            "expired_before_execution": 1,
        },
        "histograms": {
            "queue_wait": {"bounds": list(LATENCY_BUCKETS_SECONDS), "counts": counts, "sum": 0.01},
            "exec": {"bounds": list(LATENCY_BUCKETS_SECONDS), "counts": counts, "sum": 0.01},
        },
    }

    def fake_refresh():
        catalogd_stats.update_catalogd_stats(stats)
        return stats

    # The module keeps the last answer; restore it after the test.
    monkeypatch.setattr(catalogd_stats, "_snapshot", None)
    monkeypatch.setattr(catalogd_stats, "refresh_catalogd_stats_sync", fake_refresh)

    godview.refresh_catalog_writer_stats()

    assert REGISTRY.get_sample_value("catalog_writer_queue_wait_seconds_count") == 4.0
    assert REGISTRY.get_sample_value("catalog_writer_queue_wait_seconds_bucket", {"le": "0.0022"}) == 4.0
    assert REGISTRY.get_sample_value("catalog_writer_queue_wait_seconds_bucket", {"le": "0.00169"}) == 0.0
    assert REGISTRY.get_sample_value("longhouse_catalog_writer_depth") == 2.0
    assert REGISTRY.get_sample_value("longhouse_catalog_writer_rejected_busy_total") == 3.0


def test_live_wal_gauge_reads_the_live_store_wal(monkeypatch):
    import zerg.services.godview_metrics as godview

    monkeypatch.setattr("zerg.database.get_live_wal_bytes", lambda: 123)

    godview.refresh_live_wal_gauge()

    assert _gauge_value(metrics.live_sqlite_wal_bytes) == 123.0


def test_live_store_gauges_reflect_outbox_and_skip_table_bytes_by_default(tmp_path, monkeypatch):
    live_engine = make_live_engine(f"sqlite:///{tmp_path}/live-godview.db")
    initialize_live_database(live_engine)
    LiveSession = make_sessionmaker(live_engine)
    now = datetime(2026, 6, 3, 12, 0, 0, tzinfo=timezone.utc)

    with LiveSession() as live_db:
        live_db.add(
            LiveArchiveOutbox(
                idempotency_key="pending-1",
                kind="heartbeat_stamp.v1",
                payload_json="{}",
                created_at=now - timedelta(seconds=30),
                attempts=2,
                last_error="boom",
            )
        )
        live_db.add(
            LiveArchiveOutbox(
                idempotency_key="drained-1",
                kind="heartbeat_stamp.v1",
                payload_json="{}",
                created_at=now - timedelta(seconds=60),
                drained_at=now - timedelta(seconds=5),
                attempts=1,
            )
        )
        live_db.add(
            LiveSessionRow(
                session_id="11111111-1111-1111-1111-111111111111",
                provider="codex",
                device_id="cinder",
                state="attached",
                started_at=now - timedelta(minutes=1),
                last_seen_at=now,
                updated_at=now,
            )
        )
        live_db.commit()

    import zerg.services.godview_metrics as godview

    def fail_table_bytes_url():
        raise AssertionError("default live-store gauges must not walk table bytes")

    monkeypatch.delenv("LONGHOUSE_LIVE_STORE_TABLE_BYTES_METRICS", raising=False)
    monkeypatch.setattr("zerg.database.live_store_configured", lambda: True)
    monkeypatch.setattr("zerg.database.get_live_session_factory", lambda: LiveSession)
    monkeypatch.setattr(godview, "datetime", _PinnedDateTime)
    monkeypatch.setattr(godview, "_live_store_database_url", fail_table_bytes_url)
    _PinnedDateTime.pinned_now = now

    try:
        godview.refresh_live_store_gauges()
    finally:
        live_engine.dispose()

    assert _gauge_value(metrics.live_archive_outbox_pending) == 1.0
    assert _gauge_value(metrics.live_archive_outbox_failed) == 1.0
    assert _gauge_value(metrics.live_archive_outbox_max_attempts) == 2.0
    assert _gauge_value(metrics.live_archive_outbox_oldest_pending_age_seconds) == pytest.approx(30.0)
    assert _gauge_value(metrics.live_archive_outbox_last_drained_age_seconds) == pytest.approx(5.0)


def test_live_store_table_bytes_gauge_is_opt_in_and_deadline_bounded(tmp_path, monkeypatch):
    live_db_path = tmp_path / "live-table-bytes.db"
    live_engine = make_live_engine(f"sqlite:///{live_db_path}")
    initialize_live_database(live_engine)

    import zerg.services.db_diagnostics as db_diagnostics
    import zerg.services.godview_metrics as godview

    calls = {}

    def fake_table_bytes(conn, *, deadline_monotonic, progress_opcodes=100_000):
        calls["deadline_monotonic"] = deadline_monotonic
        calls["progress_opcodes"] = progress_opcodes
        return {
            "available": True,
            "error": None,
            "total_bytes": 4096,
            "total_pages": 1,
            "tables": {"live_sessions": {"bytes": 4096}},
        }

    monkeypatch.setenv("LONGHOUSE_LIVE_STORE_TABLE_BYTES_METRICS", "1")
    monkeypatch.setenv("LONGHOUSE_LIVE_STORE_TABLE_BYTES_DEADLINE_MS", "25")
    monkeypatch.setattr(godview, "_live_store_database_url", lambda: f"sqlite:///{live_db_path}")
    monkeypatch.setattr(db_diagnostics, "collect_sqlite_table_bytes_with_deadline", fake_table_bytes)

    try:
        started = godview.time.monotonic()
        godview._refresh_live_store_table_bytes_gauges(None)
    finally:
        live_engine.dispose()

    assert calls["deadline_monotonic"] >= started
    assert calls["deadline_monotonic"] <= started + 0.25
    assert _gauge_value(metrics.live_store_table_bytes, table="live_sessions") == 4096.0


def test_live_store_gauges_noop_when_not_configured(monkeypatch):
    import zerg.services.godview_metrics as godview

    def fail_factory():
        raise AssertionError("disabled live store must not open a DB")

    monkeypatch.setattr("zerg.database.live_store_configured", lambda: False)
    monkeypatch.setattr("zerg.database.get_live_session_factory", fail_factory)

    godview.refresh_live_store_gauges()


def test_storage_telemetry_emits_lag_gauges_for_all_projectors(monkeypatch):
    from types import SimpleNamespace

    import zerg.services.godview_metrics as godview

    now = datetime(2026, 12, 8, 0, 0, 0, tzinfo=timezone.utc)
    fake_snapshot = SimpleNamespace(
        fresh=True,
        last_error=None,
        last_success_timestamp=now.timestamp(),
        payload={
            "objects": {
                "raw": {"count": 10, "bytes": 1000},
                "render": {"count": 10, "bytes": 1000},
                "media": {"count": 0, "bytes": 0},
            },
            "projectors": [
                {
                    "projector": "search-v2",
                    "lagging": 2,
                    "failed": 0,
                    "claimed": 1,
                    "oldest_lag_updated_at": (now - timedelta(seconds=5)).isoformat(),
                },
                {
                    "projector": "embeddings-test-p3",
                    "lagging": 4495,
                    "failed": 0,
                    "claimed": 0,
                    "oldest_lag_updated_at": (now - timedelta(days=5)).isoformat(),
                },
            ],
            "stuck_projectors": [],
        },
    )
    monkeypatch.setattr(
        "zerg.services.storage_telemetry_snapshot.get_storage_telemetry_snapshot",
        lambda: fake_snapshot,
    )
    monkeypatch.setattr(godview, "datetime", _PinnedDateTime)
    _PinnedDateTime.pinned_now = now

    godview.refresh_storage_telemetry_gauges()

    assert _gauge_value(metrics.projector_lag_sessions, projector="search-v2") == 2.0
    assert _gauge_value(metrics.projector_lag_sessions, projector="embeddings-test-p3") == 4495.0
    assert _gauge_value(metrics.projector_oldest_lag_age_seconds, projector="embeddings-test-p3") == pytest.approx(5 * 86400.0)


class _PinnedDateTime(datetime):
    pinned_now: datetime

    @classmethod
    def now(cls, tz=None):  # noqa: D102 - test helper
        if tz is None:
            return cls.pinned_now.replace(tzinfo=None)
        return cls.pinned_now.astimezone(tz)
