"""The stop scenario cannot pass vacuously: a provider that goes on asks for the counted reply, and every oracle must hold."""

from __future__ import annotations

import os
import subprocess

import pytest

from zerg.qa import scripted_model_server as server_module
from zerg.qa import terminal_truth_stop as stop
from zerg.qa.terminal_truth_verdicts import CellSpec

BASH = [{"name": "bash", "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}}]


def _plan(cell: str = "claude/helm") -> stop.StopPlan:
    return stop.plan_stop_cell(CellSpec(*cell.split("/"), "stop"))


def _facts(**change) -> dict:
    facts = {
        "headline": "idle", "activity": "quiescent", "stop": {"state": "unavailable"}, "last_turn": "interrupted",
        "last_result": "cancelled", "turn_ends": ["interrupted"], "turn_rows": 2,
    }  # fmt: skip
    return {**facts, **change}


def _good() -> dict:
    return {
        "first_before": 1,
        "tool": [(41, "sleep 60.000001")],
        "offered": _facts(headline="executing", activity="executing", stop={"state": "available"}, last_turn=None, turn_ends=[]),
        "stop": {"http_status": 200, "dispatched": True},
        "survivors": [],
        "gone_s": 0.4,
        "stopped": _facts(),
        "first_after": 1,
        "continued": 0,
        "follow": {"status": "delivered"},
        "follow_requests": 1,
        "follow_rows": (True, "user rows=1 reply rows=1 of 5 events"),
        "kept": _facts(last_turn="completed", last_result="completed"),
    }


def _failed(plan: stop.StopPlan, obs: dict) -> list[str]:
    return [stage for stage, _name, ok, _detail in stop.judge_stop(plan, obs) if not ok]


def _asked(plan: stop.StopPlan, *later: dict) -> str:
    """Which scripted answer a request gets: the first message, then ``later`` messages after it."""

    messages = [{"role": "user", "content": plan.first}, *later]
    answer = server_module._scripted_plan({"tools": BASH, "messages": messages}, plan.turns)
    assert answer is not None
    return answer.turn_id.rsplit(":", 1)[1]


def _called(plan: stop.StopPlan) -> dict:
    command = plan.turns[-1]["tool_call"]["command"]
    return {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": command}}]}


def _result(text: str) -> dict:
    return {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": text}]}


def test_a_request_that_carries_the_stopped_command_is_counted_unless_it_is_the_follow_up() -> None:
    plan = _plan("claude/helm")
    after = {"role": "user", "content": plan.after}
    assert _asked(plan) == "first"
    # The provider went on: with the command's output, or with the error a killed command leaves (which names no marker).
    assert _asked(plan, _called(plan), _result("done")) == "continued"
    assert _asked(plan, _called(plan), _result("Exit code 143")) == "continued"
    assert _asked(plan, _called(plan), _result("Exit code 143"), after) == "after"
    # A turn of its own after the follow-up (a backgrounded command that finished) is the stopped turn coming back.
    notice = {"role": "user", "content": "Background command completed"}
    assert _asked(plan, _called(plan), after, {"role": "assistant", "content": "yes"}, notice) == "continued"


def test_the_prompt_claude_suggests_after_a_reply_is_not_the_stopped_turn_going_on() -> None:
    plan = _plan("claude/helm")
    after = {"role": "user", "content": plan.after}
    asks = {"role": "user", "content": f"Suggest what comes next. {stop.SIDE_REQUESTS['claude'][0][0]}, no quotes or explanation."}
    answered = {"role": "assistant", "content": "yes"}
    assert _asked(plan, _called(plan), _result("Exit code 143"), after, answered, asks) == "side0"


def test_a_title_omp_asks_for_beside_the_turn_is_neither_the_turn_nor_the_follow_up() -> None:
    plan = _plan("omp/helm")
    after = {"role": "user", "content": plan.after}
    title = {"role": "user", "content": "<title-request> Name this session. </title-request>"}
    assert _asked(plan, _called(plan), _result("[aborted]"), after, title).startswith("side")
    named = {"role": "system", "content": "You are a title function for a coding agent."}
    assert _asked(plan, named, after).startswith("side")
    assert _asked(plan, _called(plan), _result("[aborted]"), after) == "after"


def test_every_oracle_must_hold() -> None:
    plan = _plan()
    assert _failed(plan, _good()) == []
    breaks = {
        "first_turn": {"first_before": 0, "first_after": 0},
        "tool_running": {"tool": []},
        "stop_offered": {"offered": _facts(headline="executing", activity="executing")},
        "stop_accepted": {"stop": {"http_status": 424, "dispatched": False}},
        "tool_gone": {"survivors": [(41, "sleep 60.000001")]},
        "served_stopped": {"stopped": _facts(turn_ends=["completed"], last_turn="completed")},
        "not_continued": {"continued": 1},
        "follow_up": {"follow_requests": 2},
        "follow_up_served": {"follow_rows": (False, "user rows=1 reply rows=0 of 4 events")},
        "still_stopped": {"kept": _facts(turn_ends=[])},
    }
    assert set(breaks) == {stage for stage, *_ in stop.judge_stop(plan, _good())}
    for stage, change in breaks.items():
        assert _failed(plan, {**_good(), **change}) == [stage]


def test_codex_helm_must_keep_its_command_running_and_still_end_the_turn() -> None:
    plan = _plan("codex/helm")
    kept = {**_good(), "survivors": [(41, "sleep 60.000001")]}
    assert _failed(plan, kept) == []
    assert _failed(plan, _good()) == ["tool_gone"]  # it ends the command now: the declaration is stale
    running = _facts(activity="executing", headline="executing", turn_ends=[], last_turn=None)
    assert _failed(plan, {**kept, "stopped": running}) == ["served_stopped"]  # a dropped stop still fails


@pytest.mark.parametrize("cell", ["antigravity/helm", "antigravity/console"])
def test_antigravity_must_serve_a_session_at_rest_and_no_turn_end(cell: str) -> None:
    plan = _plan(cell)
    silent = {"turn_ends": [], "last_turn": None}
    good = {**_good(), "stopped": _facts(**silent), "kept": _facts(turn_ends=[], last_turn="completed")}
    assert _failed(plan, good) == []
    assert _failed(plan, {**good, "stopped": _facts(**silent, activity="executing")}) == ["served_stopped"]
    assert _failed(plan, _good()) == ["served_stopped", "still_stopped"]  # it serves an end now: the declaration is stale
    assert _failed(plan, {}) == [stage for stage, *_ in stop.judge_stop(plan, {})]


def test_the_first_message_sent_to_the_model_again_is_a_continued_turn() -> None:
    assert _failed(_plan(), {**_good(), "first_after": 2}) == ["not_continued"]


def test_a_cell_that_observed_nothing_fails_every_check() -> None:
    plan = _plan()
    assert _failed(plan, {}) == [stage for stage, *_ in stop.judge_stop(plan, {})]


@pytest.mark.parametrize(
    ("change", "why"),
    [
        ({"activity": "executing"}, "still shows the turn running"),
        ({"headline": "executing"}, "not at rest"),
        ({"headline": "provider_error"}, "not at rest"),  # a stop is not a failure
        ({"headline": "ended"}, "not at rest"),  # in Helm the terminal must outlive the turn
        ({"turn_ends": []}, "turn's end reads nothing"),
        ({"turn_ends": ["interrupted", "completed"]}, "turn's end reads"),
        ({"last_turn": "completed"}, "last turn reads 'completed'"),
    ],
)
def test_a_session_that_does_not_say_stopped_is_told_why(change: dict, why: str) -> None:
    assert stop.not_shown_stopped(_plan(), _facts()) == ""
    assert why in stop.not_shown_stopped(_plan(), _facts(**change))


def test_a_console_result_must_read_cancelled() -> None:
    plan = _plan("codex/console")
    assert stop.not_shown_stopped(plan, _facts(headline="ended")) == ""
    assert "not cancelled" in stop.not_shown_stopped(plan, _facts(last_result="completed"))


def test_the_served_facts_are_the_stopped_turns_own() -> None:
    plan = _plan()

    def row(role: str, text: str, outcome: str | None = None) -> dict:
        end = {"turn_end": {"outcome": outcome}} if outcome else {}
        return {"event": {"role": role, "content_text": text, **end}}

    view = {
        "session": {
            "last_turn": {"outcome": "completed"},
            "session_state": {
                "activity": {"state": "quiescent"},
                "presentation": {"primary": {"key": "idle"}},
                "control": {"actions": {"interrupt": {"state": "unavailable"}}},
            },
        },
        "projection": {
            "items": [
                row("assistant", "an earlier turn", "completed"),
                row("user", plan.first),
                row("assistant", "", "interrupted"),
                row("user", plan.after),
                row("assistant", "yes", "completed"),
            ]
        },
    }
    facts = stop.served_facts(plan, view)
    assert facts["turn_ends"] == ["interrupted"] and facts["turn_rows"] == 2
    assert (facts["headline"], facts["activity"], facts["last_turn"]) == ("idle", "quiescent", "completed")
    assert stop.served_facts(plan, {})["turn_ends"] == []


def test_the_command_is_found_by_its_own_duration_and_a_dead_one_is_not() -> None:
    plan = _plan()
    child = subprocess.Popen(["sleep", plan.tool])
    try:
        assert child.pid in {pid for pid, _command in stop.tool_processes(plan)}
        assert stop.tool_processes(_plan()) == []  # another cell's command
    finally:
        child.kill()
        os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOWAIT)  # dead and not yet reaped: a zombie in the process list
        left = stop.tool_processes(plan)
        child.wait()
    assert left == []


def test_only_cells_with_a_real_stop_are_measured() -> None:
    for provider in ("claude", "codex", "opencode", "pi", "omp", "antigravity"):
        for mode in ("helm", "console"):
            assert not _plan(f"{provider}/{mode}").not_measured
    for cell in ("cursor/helm", "cursor/console", "claude/shadow"):
        plan = _plan(cell)
        assert plan.not_measured.startswith("not measured: ") and not plan.turns


def test_a_provider_whose_contract_has_no_stop_is_not_measured(monkeypatch, tmp_path) -> None:
    contracts = tmp_path / "contracts.json"
    contracts.write_text('{"providers": [{"provider": "codex", "machine_control_supports": ["codex.interrupt"]}]}')
    monkeypatch.setattr(stop, "CONTRACTS", contracts)
    assert not _plan("codex/helm").not_measured
    assert "gives codex/console no stop" in _plan("codex/console").not_measured


def test_a_run_of_only_not_measured_cells_fails(tmp_path) -> None:
    from zerg.qa import terminal_truth

    engine = tmp_path / "engine"
    engine.write_text("")
    assert terminal_truth.main(["run", "--scenario", "stop", "--engine", str(engine), "--cell", "cursor/helm"]) == 1


def test_the_push_gate_runs_every_measurable_stop_cell() -> None:
    from zerg.qa import terminal_truth_parallel as parallel

    plan = parallel.make_plan(scenarios=parallel.ALL_SCENARIOS, providers=None, modes=None, with_mutations=False, only=None)
    cells = {unit.cell for unit in plan.units.values() if unit.scenario == "stop"}
    assert cells == {f"{p}/{m}" for p in ("claude", "codex", "opencode", "pi", "omp", "antigravity") for m in ("helm", "console")}
