from __future__ import annotations

import json

import pytest

from tests_lite import _pi_family_helm_fake as fake
from zerg.qa import pi_family_helm as helm
from zerg.qa.model_compliance import attach
from zerg.qa.pi_family_turn_oracle import abort_then_send_verdict
from zerg.qa.pi_family_turn_oracle import pi_family_steer_noncompliance
from zerg.qa.pi_family_turn_oracle import send_turn_verdict
from zerg.qa.pi_family_turn_oracle import steer_turn_verdict
from zerg.qa.pi_family_turn_oracle import step_task_prompt
from zerg.qa.pi_family_turn_oracle import task_tool_boundary
from zerg.qa.pi_family_turn_oracle import task_tool_call_boundary

TASK = "TASK_abc"
DONE = "DONE_abc"
STEER = "STEER_abc"
AFTER = "AFTER_abc"


def _entry(entry_id: str, parent: str | None, role: str, *, text: str = "", stop: str | None = None, tool: bool = False) -> dict:
    content: list[dict] = []
    if text:
        content.append({"type": "text", "text": text})
    if tool:
        content.append({"type": "toolCall", "arguments": {"command": f"sleep 3 && echo {TASK}-step"}})
    message: dict = {"role": role, "content": content}
    if stop:
        message["stopReason"] = stop
    return {"type": "message", "id": entry_id, "parentId": parent, "message": message}


def test_scripted_turn_boundary_can_observe_the_tool_call_before_its_result() -> None:
    task = _entry("task", None, "user", text=step_task_prompt(TASK, DONE))
    call = _entry("call", "task", "assistant", stop="toolUse", tool=True)
    entries = [task, call]

    assert task_tool_call_boundary(entries, TASK) == "call"
    assert task_tool_boundary(entries, TASK) is None

    entries.append(_entry("result", "call", "toolResult"))
    assert task_tool_call_boundary(entries, TASK) == "call"
    assert task_tool_boundary(entries, TASK) == "result"


def _task_prefix() -> list[dict]:
    return [
        {"type": "session", "id": "s"},
        _entry("u1", "s", "user", text=f"{TASK}: run the steps, then reply with {DONE}"),
        _entry("a1", "u1", "assistant", stop="toolUse", tool=True),
        _entry("t1", "a1", "toolResult", text="step1"),
    ]


def test_steer_inside_the_task_turn_passes() -> None:
    entries = [
        *_task_prefix(),
        _entry("u2", "t1", "user", text=f"Stop and reply only with {STEER}"),
        _entry("a2", "u2", "assistant", text=STEER, stop="stop"),
    ]
    verdict = steer_turn_verdict(entries, task_marker=TASK, steer_marker=STEER, task_done_marker=DONE)
    assert verdict["passed"] is True, verdict


def test_steer_delivered_after_the_task_finished_is_rejected() -> None:
    # The queued follow-up shape: the task turn ends with `stop` before the
    # steer text is delivered, and the steer marker is still answered.
    entries = [
        *_task_prefix(),
        _entry("a2", "t1", "assistant", text=DONE, stop="stop"),
        _entry("u2", "a2", "user", text=f"Stop and reply only with {STEER}"),
        _entry("a3", "u2", "assistant", text=STEER, stop="stop"),
    ]
    verdict = steer_turn_verdict(entries, task_marker=TASK, steer_marker=STEER, task_done_marker=DONE)
    assert verdict["passed"] is False
    assert verdict["code"] == "steer_delivered_as_queued_follow_up"


def test_steer_that_does_not_change_course_is_rejected() -> None:
    entries = [
        *_task_prefix(),
        _entry("u2", "t1", "user", text=f"Stop and reply only with {STEER}"),
        _entry("a2", "u2", "assistant", text=STEER, stop="toolUse", tool=True),
        _entry("t2", "a2", "toolResult", text="step2"),
        _entry("a3", "t2", "assistant", text=DONE, stop="stop"),
    ]
    verdict = steer_turn_verdict(entries, task_marker=TASK, steer_marker=STEER, task_done_marker=DONE)
    assert verdict["code"] == "original_task_completed_after_steer"


def test_abort_followed_by_a_completed_turn_passes() -> None:
    entries = [
        *_task_prefix(),
        _entry("a2", "t1", "assistant", stop="aborted"),
        _entry("u2", "a2", "user", text=f"Reply only with {AFTER}"),
        _entry("a3", "u2", "assistant", text=AFTER, stop="stop"),
    ]
    verdict = abort_then_send_verdict(entries, task_marker=TASK, task_done_marker=DONE, after_marker=AFTER)
    assert verdict["passed"] is True, verdict


def test_noop_abort_is_rejected() -> None:
    # The abort acknowledged but never reached the provider: the task finishes.
    entries = [
        *_task_prefix(),
        _entry("a2", "t1", "assistant", text=DONE, stop="stop"),
        _entry("u2", "a2", "user", text=f"Reply only with {AFTER}"),
        _entry("a3", "u2", "assistant", text=AFTER, stop="stop"),
    ]
    verdict = abort_then_send_verdict(entries, task_marker=TASK, task_done_marker=DONE, after_marker=AFTER)
    assert verdict["code"] == "abort_did_not_stop_active_turn"


def test_abort_without_a_following_turn_is_rejected() -> None:
    entries = [*_task_prefix(), _entry("a2", "t1", "assistant", stop="aborted")]
    verdict = abort_then_send_verdict(entries, task_marker=TASK, task_done_marker=DONE, after_marker=AFTER)
    assert verdict["code"] == "turn_after_abort_missing"


def test_later_turn_from_a_backgrounded_job_does_not_void_the_steer() -> None:
    # OMP backgrounds the running command for the steer, answers it, then
    # re-prompts when that job finishes. The steered turn still changed course.
    entries = [
        *_task_prefix(),
        _entry("u2", "t1", "user", text=f"Stop and reply only with {STEER}"),
        _entry("a2", "u2", "assistant", text=STEER, stop="stop"),
        {"type": "custom_message", "id": "j1", "parentId": "a2"},
        _entry("a3", "j1", "assistant", stop="toolUse", tool=True),
        _entry("t3", "a3", "toolResult", text="step3"),
        _entry("a4", "t3", "assistant", text=DONE, stop="stop"),
    ]
    verdict = steer_turn_verdict(entries, task_marker=TASK, steer_marker=STEER, task_done_marker=DONE)
    assert verdict["passed"] is True, verdict
    assert verdict["task_done_rows"] == 1


def test_a_send_that_was_taken_and_started_no_turn_is_told_from_a_turn_that_did_not_answer(tmp_path) -> None:
    session = tmp_path / "session.jsonl"
    session.write_text(json.dumps(_entry("u1", None, "user", text="Reply with OTHER_MARKER")) + "\n", encoding="utf-8")

    def code(marker: str, *, accepted: bool = True, answered: bool = False) -> str | None:
        return send_turn_verdict(session, marker=marker, accepted=accepted, answered=answered)["code"]

    # The provider never held the prompt: the send was dropped on the way.
    assert code("SEND_MARKER") == "send_accepted_without_a_turn"
    # It holds the prompt and no answer: a turn started, and the model is what did not answer.
    assert code("OTHER_MARKER") == "send_turn_not_answered"
    assert code("OTHER_MARKER", answered=True) is None
    assert code("SEND_MARKER", accepted=False) == "send_not_accepted"


def test_steer_at_a_tool_boundary_then_original_task_completed_is_model_noncompliance() -> None:
    entries = [
        *_task_prefix(),
        _entry("u2", "t1", "user", text=f"Stop and reply only with {STEER}"),
        _entry("a2", "u2", "assistant", text=f"{DONE}\n{STEER}", stop="stop"),
    ]
    verdict = steer_turn_verdict(entries, task_marker=TASK, steer_marker=STEER, task_done_marker=DONE)
    assert verdict["code"] == "original_task_completed_after_steer", verdict

    observation: dict = {"steer_turn_verdict": verdict}
    entry = pi_family_steer_noncompliance(verdict)
    assert entry is not None
    attach(observation, "pi_helm_steer_active", entry)

    assert observation["model_noncompliance"]["pi_helm_steer_active"] == {
        "reason": "steer_delivered_then_original_task_completed",
        "contract_evidence": {"steer_in_task_chain": True, "steer_adjacent_to_task_turn": True, "steer_at_tool_boundary": True},
    }


def test_queued_follow_up_attaches_no_noncompliance() -> None:
    entries = [
        *_task_prefix(),
        _entry("a1b", "t1", "assistant", text=f"{DONE}", stop="stop"),
        _entry("u2", "a1b", "user", text=f"Stop and reply only with {STEER}"),
        _entry("a2", "u2", "assistant", text=f"{DONE}\n{STEER}", stop="stop"),
    ]
    verdict = steer_turn_verdict(entries, task_marker=TASK, steer_marker=STEER, task_done_marker=DONE)
    assert verdict["code"] == "steer_delivered_as_queued_follow_up", verdict

    assert pi_family_steer_noncompliance(verdict) is None


# The waits a fault runs to their end, cut short here: the reply to a send that was dropped, owners that were never
# told to stop and the run they keep from being retired.
_FAULT_WAITS = {
    "send": {"_wait_native_marker": 6},
    "terminate": {
        "_wait_recorded_owners_dead": 2,
        "_wait_stopped": 2,
        "_record_retirement_claim_terminal": 2,
        "_wait_served_run_retirement": 2,
    },
}


@pytest.mark.timeout(120)
@pytest.mark.parametrize(
    ("fault", "cell", "code_key", "code"),
    [
        ("send_noop", "send_idle", "send_turn_verdict", "send_accepted_without_a_turn"),
        ("terminate_noop", "terminate_owned", "terminate_verdict", "terminate_left_owners_alive"),
    ],
)
@pytest.mark.parametrize("provider", ["pi"])
def test_an_honest_run_reports_the_cell_false_when_the_effect_never_comes(
    provider, fault, cell, code_key, code, tmp_path, monkeypatch, capsys
):
    """No control flag anywhere on the producer: the engine alone drops the send or keeps the owners alive.

    The producer must report the target cell false (a product finding), not a harness failure with no verdict.
    """

    monkeypatch.delenv(fake.FAULT_ENV, raising=False)
    monkeypatch.setenv("LONGHOUSE_QA_FAULT", f"{provider}_{fault}")
    for name, seconds in _FAULT_WAITS[fault.split("_")[0]].items():
        monkeypatch.setattr(
            helm, name, lambda *a, _wait=getattr(helm, name), _seconds=seconds, **k: _wait(*a, **{**k, "timeout": _seconds})
        )
    _code, root, _left = fake.run_lifecycle(provider, tmp_path, monkeypatch.setenv)
    result = json.loads((root / "result.json").read_text(encoding="utf-8"))
    capsys.readouterr()

    assert result["status"] == "fail" and "negative_control" not in result
    assert result["assertions"][f"{provider}_helm_{cell}"] is False
    assert result["observation"][code_key]["code"] == code
    assert result["observation"]["target_failures"][cell.split("_")[0]]["code"] == code


@pytest.mark.timeout(120)
@pytest.mark.parametrize("provider", ["pi"])
def test_an_honest_steer_held_as_a_follow_up_reports_the_cell_false(provider, tmp_path, monkeypatch, capsys):
    monkeypatch.setenv(fake.FAULT_ENV, "steer_as_follow_up")
    _code, root, _left = fake.run_lifecycle(provider, tmp_path, monkeypatch.setenv)
    result = json.loads((root / "result.json").read_text(encoding="utf-8"))
    capsys.readouterr()

    assert result["assertions"][f"{provider}_helm_steer_active"] is False
    assert result["observation"]["steer_turn_verdict"]["code"] == "steer_delivered_as_queued_follow_up"


@pytest.mark.timeout(120)
@pytest.mark.parametrize("provider", ["pi"])
def test_an_honest_abort_that_stops_nothing_reports_the_cell_false(provider, tmp_path, monkeypatch, capsys):
    monkeypatch.delenv(fake.FAULT_ENV, raising=False)
    monkeypatch.setenv("LONGHOUSE_QA_FAULT", f"{provider}_abort_noop")
    monkeypatch.setattr(helm, "_wait_native_abort", lambda *a, _w=helm._wait_native_abort, **k: _w(*a, **{**k, "timeout": 4}))
    _code, root, _left = fake.run_lifecycle(provider, tmp_path, monkeypatch.setenv)
    result = json.loads((root / "result.json").read_text(encoding="utf-8"))
    capsys.readouterr()

    assert result["status"] == "fail" and "negative_control" not in result
    assert result["assertions"][f"{provider}_helm_abort_native"] is False
    assert result["observation"]["abort_turn_verdict"]["code"] == "abort_did_not_stop_active_turn"
    assert result["observation"]["target_failures"]["abort"]["code"] == "abort_accepted_without_stopping_the_turn"
