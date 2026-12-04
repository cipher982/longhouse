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
