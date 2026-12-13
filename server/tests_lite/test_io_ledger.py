from __future__ import annotations

import asyncio
from pathlib import Path

from zerg.services import io_ledger


def _row(at: str, *, pid: int, wbytes: int, source: int, catalogd_write: int, op_chars: int) -> dict:
    return {
        "at": at,
        "api_pid": pid,
        "cgroup": {"wbytes": wbytes, "rbytes": 0},
        "processes": {"catalogd": {"write_bytes": catalogd_write, "read_bytes": 0}},
        "ingest": {"envelopes": source // 100, "source_bytes": source, "stored_bytes": source // 4, "wire_bytes": source // 5},
        "catalog": {"write_chars_by_op": {"commit_raw_object": op_chars}},
        "files": {"longhouse-live.db": {"bytes": 10, "extents": 3}},
    }


def test_summary_sums_intervals_and_skips_a_restart() -> None:
    rows = [
        _row("2026-12-10T00:00:00+00:00", pid=1, wbytes=1_000, source=100, catalogd_write=500, op_chars=40),
        _row("2026-12-10T00:10:00+00:00", pid=1, wbytes=6_000, source=200, catalogd_write=3_500, op_chars=240),
        # A restart: every counter starts again from small numbers. The pair across it is skipped.
        _row("2026-12-10T00:20:00+00:00", pid=2, wbytes=100, source=0, catalogd_write=10, op_chars=0),
        _row("2026-12-10T00:30:00+00:00", pid=2, wbytes=5_100, source=100, catalogd_write=2_010, op_chars=100),
    ]

    summary = io_ledger.summarize(rows)

    assert summary["covered_seconds"] == 1200
    assert summary["disk_write_bytes"] == 10_000
    assert summary["transcript_source_bytes"] == 200
    assert summary["amplification"] == 50.0
    assert summary["process_write_bytes"] == {"catalogd": 5_000}
    assert summary["catalog_write_chars_by_op"] == {"commit_raw_object": 300}


def test_summary_without_transcript_has_no_ratio() -> None:
    rows = [
        _row("2026-12-10T00:00:00+00:00", pid=1, wbytes=0, source=0, catalogd_write=0, op_chars=0),
        _row("2026-12-10T00:10:00+00:00", pid=1, wbytes=500, source=0, catalogd_write=0, op_chars=0),
    ]
    assert io_ledger.summarize(rows)["amplification"] is None


def test_rows_round_trip_and_the_report_window(tmp_path: Path) -> None:
    from datetime import UTC
    from datetime import datetime

    io_ledger.append_row(tmp_path, _row("2026-12-09T00:00:00+00:00", pid=1, wbytes=0, source=0, catalogd_write=0, op_chars=0))
    io_ledger.append_row(tmp_path, _row("2026-12-10T00:00:00+00:00", pid=1, wbytes=0, source=0, catalogd_write=0, op_chars=0))

    assert len(io_ledger.read_rows(tmp_path)) == 2
    assert len(io_ledger.read_rows(tmp_path, since=datetime(2026, 12, 9, 12, tzinfo=UTC))) == 1


def test_sample_runs_without_proc_or_catalog(tmp_path: Path, monkeypatch) -> None:
    (tmp_path / "longhouse-live.db").write_bytes(b"x" * 4096)

    async def no_catalog() -> None:
        return None

    monkeypatch.setattr(io_ledger, "_catalog_ops", no_catalog)
    io_ledger.record_ingest(source_bytes=10, stored_bytes=3, wire_bytes=2)

    row = asyncio.run(io_ledger.take_sample(tmp_path, extents=True))

    assert row["files"]["longhouse-live.db"]["bytes"] == 4096
    assert row["ingest"]["source_bytes"] >= 10
    assert row["catalog"] is None


def test_summary_reports_stall_time_and_refaults() -> None:
    first = _row("2026-12-10T00:00:00+00:00", pid=1, wbytes=0, source=0, catalogd_write=0, op_chars=0)
    second = _row("2026-12-10T00:10:00+00:00", pid=1, wbytes=0, source=0, catalogd_write=0, op_chars=0)
    first |= {"pressure": {"io": {"full_total_us": 1_000}}, "memory": {"workingset_refault_file": 5, "events_max": 0}}
    second |= {"pressure": {"io": {"full_total_us": 41_000}}, "memory": {"workingset_refault_file": 9, "events_max": 2}}

    summary = io_ledger.summarize([first, second])

    assert summary["io_full_stall_us"] == 40_000
    assert summary["workingset_refault_file"] == 4
    assert summary["memory_max_events"] == 2


def test_report_compares_builds_despite_reused_container_pid() -> None:
    rows = []
    for i, (build, epoch, writes) in enumerate(
        [("a", "one", 0), ("a", "one", 120), ("b", "two", 200), ("b", "two", 230), ("a", "three", 500)]
    ):
        row = _row(f"2026-12-10T00:0{i}:00+00:00", pid=1, wbytes=writes * 4096, source=0, catalogd_write=0, op_chars=0)
        row.update(build_commit=build, runtime_epoch=epoch)
        row["cgroup"]["wios"] = writes
        row["ingest"]["coalesced_preview_frames"] = i * 10
        rows.append(row)
    report = io_ledger.report(rows)
    assert report["covered_seconds"] == 120
    assert report["write_ops"] == 150
    assert report["mean_write_bytes"] == 4096
    assert report["coalesced_preview_frames"] == 20
    assert report["by_build"]["a"]["write_iops"] == 2
    assert report["by_build"]["b"]["write_iops"] == 0.5
    del rows[1]["cgroup"]["wios"]
    assert io_ledger.report(rows)["by_build"]["a"]["write_iops"] is None
