import logging
from types import SimpleNamespace

from zerg.services import served_state_log
from zerg.services.served_state_log import record_served_state


def _response(session_id: str, *, key: str, label: str, run_lifecycle: str = "running"):
    return SimpleNamespace(
        id=session_id,
        timeline_anchor_at=None,
        last_activity_at=None,
        session_state=SimpleNamespace(
            commit_seq=7,
            presentation=SimpleNamespace(
                primary=SimpleNamespace(key=key, label=label, tone="running"),
                signal=SimpleNamespace(state="working"),
            ),
            activity=SimpleNamespace(state="executing", raw_kind="running", source="claude_print", observed_at=None),
            run=SimpleNamespace(id="run-1", lifecycle=run_lifecycle),
        ),
    )


def test_logs_only_when_what_a_reader_sees_changes(caplog, monkeypatch):
    monkeypatch.setattr(served_state_log, "_last", served_state_log.OrderedDict())
    caplog.set_level(logging.INFO, logger=served_state_log.__name__)

    record_served_state(_response("s1", key="executing", label="Running a command"), surface="timeline")
    record_served_state(_response("s1", key="executing", label="Running a command"), surface="timeline")
    record_served_state(_response("s1", key="executing", label="Running a command"), surface="detail")
    record_served_state(_response("s1", key="idle", label="Idle", run_lifecycle="ended"), surface="timeline")

    lines = [record.getMessage() for record in caplog.records]
    assert len(lines) == 3
    assert "surface=timeline primary=executing" in lines[0] and "was=None" in lines[0]
    assert "surface=detail" in lines[1]
    assert "primary=idle label='Idle'" in lines[2] and "was=executing:'Running a command'" in lines[2]


def test_memory_is_bounded(monkeypatch):
    monkeypatch.setattr(served_state_log, "_last", served_state_log.OrderedDict())
    monkeypatch.setattr(served_state_log, "_MAX_SESSIONS", 3)
    for index in range(5):
        record_served_state(_response(f"s{index}", key="idle", label="Idle"), surface="timeline")
    assert list(served_state_log._last) == [("s2", "timeline"), ("s3", "timeline"), ("s4", "timeline")]


def test_logs_idle_anchor_jump_and_delegation_count_changes(caplog, monkeypatch):
    monkeypatch.setattr(served_state_log, "_last", served_state_log.OrderedDict())
    caplog.set_level(logging.INFO, logger=served_state_log.__name__)

    r1 = _response("s1", key="idle", label="Idle", run_lifecycle="ended")
    r1.timeline_anchor_at = "2026-12-04T00:41:00+00:00"
    r1.session_state.delegation = SimpleNamespace(count=0)
    r2 = _response("s1", key="idle", label="Idle", run_lifecycle="ended")
    r2.timeline_anchor_at = "2026-12-03T17:43:31+00:00"
    r2.session_state.delegation = SimpleNamespace(count=0)
    r3 = _response("s1", key="idle", label="Idle", run_lifecycle="ended")
    r3.timeline_anchor_at = "2026-12-03T17:43:31+00:00"
    r3.session_state.delegation = SimpleNamespace(count=3)

    record_served_state(r1, surface="timeline")
    record_served_state(r2, surface="timeline")
    record_served_state(r3, surface="timeline")

    lines = [record.getMessage() for record in caplog.records]
    assert len(lines) == 3
    assert "anchor=2026-12-03T17:43:31+00:00" in lines[1]
    assert "delegation_count=3" in lines[2]
