from __future__ import annotations

from types import SimpleNamespace

import zerg.services.historical_admission as admission


def _disk_usage(*, free: int, total: int = 1000):
    return SimpleNamespace(total=total, used=total - free, free=free)


def test_disk_watermark_pauses_historical_work(monkeypatch, tmp_path):
    admission.reset_historical_admission_for_tests()
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", "200")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", "0.10")
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=100))

    decision = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=10, stored_bytes=0)

    assert decision.admitted is False
    assert decision.reason == "disk_watermark"
    assert decision.disk_free_bytes == 100


def test_historical_byte_budget_refuses_burst_without_affecting_disk(monkeypatch, tmp_path):
    admission.reset_historical_admission_for_tests()
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", "0")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", "0")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_BYTES_PER_SECOND", "10")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_BURST_BYTES", "10")
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=900))

    first = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=8, stored_bytes=0)
    second = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=8, stored_bytes=0)

    assert first.admitted is True
    assert second.admitted is False
    assert second.reason == "historical_byte_budget"
    assert second.retry_after_seconds >= 1


def test_historical_unit_larger_than_burst_is_explicitly_rejected(monkeypatch, tmp_path):
    admission.reset_historical_admission_for_tests()
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", "0")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", "0")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_BYTES_PER_SECOND", "10")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_BURST_BYTES", "10")
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=900))

    decision = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=11, stored_bytes=0)

    assert decision.admitted is False
    assert decision.reason == "historical_unit_exceeds_burst"


def test_live_admission_skips_repair_byte_bucket_but_keeps_disk_safety(monkeypatch, tmp_path):
    admission.reset_historical_admission_for_tests()
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", "200")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", "0.10")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_BYTES_PER_SECOND", "10")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_BURST_BYTES", "10")
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=900))

    live = admission.evaluate_historical_admission(
        root=tmp_path,
        admitted_bytes=8,
        stored_bytes=0,
        enforce_byte_budget=False,
    )
    repair_first = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=8, stored_bytes=0)
    repair_second = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=8, stored_bytes=0)

    assert live.admitted is True
    assert repair_first.admitted is True
    assert repair_second.reason == "historical_byte_budget"

    admission.reset_historical_admission_for_tests()
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=100))
    unsafe_live = admission.evaluate_historical_admission(
        root=tmp_path,
        admitted_bytes=1,
        stored_bytes=0,
        enforce_byte_budget=False,
    )
    assert unsafe_live.reason == "disk_watermark"


def test_stored_byte_ceiling_uses_accounted_bytes_not_tenant_estimates(monkeypatch, tmp_path):
    admission.reset_historical_admission_for_tests()
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", "0")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", "0")
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "100")
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=900))

    below = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=10, stored_bytes=99)
    at_limit = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=10, stored_bytes=100)
    unknown = admission.evaluate_historical_admission(root=tmp_path, admitted_bytes=10, stored_bytes=None)

    assert below.admitted is True
    assert at_limit.reason == "stored_byte_ceiling"
    assert unknown.reason == "stored_usage_unavailable"


def test_legacy_archive_can_skip_storage_ceiling_but_keeps_disk_watermark(monkeypatch, tmp_path):
    admission.reset_historical_admission_for_tests()
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", "0")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", "0")
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "1")
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=900))

    decision = admission.evaluate_historical_admission(
        root=tmp_path,
        admitted_bytes=10,
        stored_bytes=None,
        enforce_stored_ceiling=False,
    )

    assert decision.admitted is True


def test_import_budget_counts_transcript_bytes_and_the_ceiling_counts_the_disk(monkeypatch, tmp_path):
    admission.reset_historical_admission_for_tests()
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", "0")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", "0")
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "1000")
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=900))

    # The ceiling is DISK_CEILING_MULTIPLE times the budget.
    assert admission.import_budget_bytes() == 400

    def decide(source: int, *, history: bool, stored: int = 0, admitted_bytes: int = 10):
        return admission.evaluate_historical_admission(
            root=tmp_path,
            admitted_bytes=admitted_bytes,
            stored_bytes=stored,
            history_source_bytes=source,
            enforce_byte_budget=False,
            import_history=history,
        )

    assert decide(390, history=True).admitted is True
    overshoot = decide(391, history=True)
    assert (overshoot.admitted, overshoot.reason, overshoot.retry_after_seconds) == (False, "import_budget_reached", 900)
    assert (overshoot.stored_bytes, overshoot.stored_ceiling_bytes) == (391, 400)
    at_budget = decide(400, history=True)
    assert (at_budget.admitted, at_budget.reason) == (False, "import_budget_reached")
    # Indexes, renders and journals do not spend the budget: 300 transcript
    # bytes import even with 900 bytes on disk (the W1 stall, 2026-12-08).
    assert decide(300, history=True, stored=900).admitted is True
    # The ceiling still guards the disk for history and live work alike.
    assert decide(300, history=True, stored=1000).reason == "stored_byte_ceiling"
    # Live work is not held to the budget, only to the ceiling.
    assert decide(400, history=False, stored=999).admitted is True
    assert decide(400, history=False, stored=1000).reason == "stored_byte_ceiling"
    # Unknown transcript bytes hold history rather than guess.
    unknown = admission.evaluate_historical_admission(
        root=tmp_path, admitted_bytes=10, stored_bytes=0, history_source_bytes=None, enforce_byte_budget=False, import_history=True
    )
    assert (unknown.admitted, unknown.reason) == (False, "stored_usage_unavailable")


def test_import_budget_counts_committed_bytes_since_snapshot_and_resets_on_newer_snapshot(monkeypatch, tmp_path):
    admission.reset_historical_admission_for_tests()
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_BYTES", "0")
    monkeypatch.setenv("LONGHOUSE_HISTORICAL_MIN_FREE_RATIO", "0")
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "1250")
    monkeypatch.setattr(admission.shutil, "disk_usage", lambda _path: _disk_usage(free=900))

    snap_t1 = 100.0
    assert admission.committed_bytes_since_snapshot(snap_t1) == 0
    assert admission.committed_source_bytes_since_snapshot(snap_t1) == 0

    # The snapshot still reads 100 transcript bytes, but 350 have committed since snap_t1.
    admission.record_committed_storage_bytes(40, source_bytes=200, snapshot_refreshed_at=snap_t1)
    admission.record_committed_storage_bytes(30, source_bytes=150, snapshot_refreshed_at=snap_t1)
    assert admission.committed_bytes_since_snapshot(snap_t1) == 70
    delta = admission.committed_source_bytes_since_snapshot(snap_t1)
    assert delta == 350

    def decide(admitted_bytes: int):
        return admission.evaluate_historical_admission(
            root=tmp_path,
            admitted_bytes=admitted_bytes,
            stored_bytes=100,
            history_source_bytes=100,
            committed_source_since_snapshot=delta,
            enforce_byte_budget=False,
            import_history=True,
        )

    assert decide(50).admitted is True
    would_overshoot = decide(51)
    assert (would_overshoot.admitted, would_overshoot.reason, would_overshoot.stored_bytes) == (False, "import_budget_reached", 450)

    # A newer snapshot timestamp resets both local deltas to 0.
    snap_t2 = 115.0
    assert admission.committed_source_bytes_since_snapshot(snap_t2) == 0
    assert admission.committed_bytes_since_snapshot(snap_t2) == 0
    # A late commit tagged with the older snapshot timestamp is ignored.
    assert admission.record_committed_storage_bytes(999, source_bytes=999, snapshot_refreshed_at=snap_t1) == 0
    assert admission.committed_source_bytes_since_snapshot(snap_t2) == 0


def test_derived_work_pauses_before_the_ceiling_refuses_history(monkeypatch):
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "1000")
    assert admission.derived_work_paused(899) is False
    assert admission.derived_work_paused(900) is True
    assert admission.derived_work_paused(None) is False
    monkeypatch.delenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING")
    assert admission.derived_work_paused(10**12) is False


def test_import_budget_override_and_no_ceiling(monkeypatch):
    monkeypatch.delenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", raising=False)
    monkeypatch.setenv("LONGHOUSE_IMPORT_BUDGET_BYTES", "300")
    assert admission.import_budget_bytes() == 0, "a tenant with no ceiling has no import budget"
    monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "1000")
    assert admission.import_budget_bytes() == 300
    monkeypatch.setenv("LONGHOUSE_IMPORT_BUDGET_BYTES", "5000")
    assert admission.import_budget_bytes() == 1000, "never above the ceiling"
