from __future__ import annotations

import sys

import pytest

from zerg.searchd import io_meter


def test_meter_attributes_deltas_to_labels_and_reports_since_last() -> None:
    meter = io_meter.IoMeter()
    zero = dict.fromkeys(("read_bytes", "rchar", "write_bytes", "wchar"), 0)
    meter.record("search.index.publish.v2", zero, {**zero, "read_bytes": 5_000_000, "rchar": 6_000_000})
    meter.record("search.query.v2", zero, {**zero, "read_bytes": 1_000})
    meter.record("ignored", None, zero)

    first = meter.summary_since_last()
    assert [label for label, _ in first] == ["search.index.publish.v2", "search.query.v2"]
    assert first[0][1]["read_bytes"] == 5_000_000 and first[0][1]["calls"] == 1
    assert meter.summary_since_last() == []


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="per-thread /proc io is Linux only")
def test_metered_executor_labels_jobs_with_the_submitting_context(tmp_path) -> None:
    target = tmp_path / "blob"
    token = io_meter.current_label.set("test.write")
    try:
        with io_meter.MeteredExecutor(max_workers=1) as executor:
            executor.submit(target.write_bytes, b"x" * 65536).result()
    finally:
        io_meter.current_label.reset(token)
    assert io_meter.METER.totals()["test.write"]["wchar"] >= 65536


def test_metered_executor_runs_jobs_where_proc_is_missing() -> None:
    with io_meter.MeteredExecutor(max_workers=1) as executor:
        assert executor.submit(lambda value: value * 2, 21).result() == 42


def test_a_heavy_call_is_logged_on_its_own_with_its_subject(monkeypatch, caplog):
    from zerg.searchd import io_meter

    monkeypatch.setattr(io_meter, "HEAVY_CALL_SECONDS", 0.0)
    meter = io_meter.IoMeter()
    with caplog.at_level("INFO", logger=io_meter.__name__):
        assert meter.measure("search.index.publish.v2", lambda: 7, subject="session-1") == 7
    lines = [record.getMessage() for record in caplog.records if "searchd heavy call" in record.getMessage()]
    assert len(lines) == 1
    assert "search.index.publish.v2" in lines[0] and "subject=session-1" in lines[0]


def test_an_ordinary_call_is_not_logged(caplog):
    from zerg.searchd import io_meter

    meter = io_meter.IoMeter()
    with caplog.at_level("INFO", logger=io_meter.__name__):
        meter.measure("search.ping.v2", lambda: None, subject=None)
    assert not [record for record in caplog.records if "searchd heavy call" in record.getMessage()]
