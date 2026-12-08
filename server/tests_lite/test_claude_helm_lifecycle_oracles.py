"""Claude Helm lifecycle oracles judge Claude's own transcript turn boundaries.

The row shapes mirror claude 2.1.273 transcripts: a Runtime Host send arrives
as a ``user`` row wrapped in ``<channel>``, a steer delivered inside the active
turn arrives as a ``queued_command`` attachment (or, from claude 2.1.274, as the
lifecycle hook's ``hook_additional_context``), and every turn closes with a
``system/turn_duration`` row.
"""

from __future__ import annotations

from zerg.qa.claude_helm_lifecycle import TYPED_PROMPT_MAX_CHARS
from zerg.qa.claude_helm_lifecycle import abort_setup_prompt
from zerg.qa.claude_helm_lifecycle import abort_stopped_tool
from zerg.qa.claude_helm_lifecycle import abort_stopped_turn
from zerg.qa.claude_helm_lifecycle import claude_steer_noncompliance
from zerg.qa.claude_helm_lifecycle import lifecycle_assertions
from zerg.qa.claude_helm_lifecycle import negative_control_verdict
from zerg.qa.claude_helm_lifecycle import owner_send_is_user_input
from zerg.qa.claude_helm_lifecycle import send_outcome
from zerg.qa.claude_helm_lifecycle import steer_landed_in_turn
from zerg.qa.claude_helm_lifecycle import steer_setup_prompt

STEP = "lh_claude_step_x"
STEERED = "LONGHOUSE_CLAUDE_STEERED_x"
DONE = "LONGHOUSE_CLAUDE_UNSTEERED_x"


def _prompt(text: str) -> dict:
    return {"type": "user", "message": {"role": "user", "content": f'<channel source="longhouse-channel">\n{text}\n</channel>'}}


def _queued(text: str) -> dict:
    return {"type": "attachment", "attachment": {"type": "queued_command", "prompt": f'<channel intent="steer">{text}</channel>'}}


def _bash(command: str, timestamp: str | None = None) -> dict:
    row: dict = {"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Bash", "input": {"command": command}}]}}
    if timestamp is not None:
        row["timestamp"] = timestamp
    return row


def _ts(stamp: str) -> float:
    from datetime import datetime

    return datetime.fromisoformat(stamp.replace("Z", "+00:00")).timestamp()


def _text(text: str) -> dict:
    return {"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}


def _end(timestamp: str = "2026-09-16T19:40:00Z") -> dict:
    return {"type": "system", "subtype": "turn_duration", "timestamp": timestamp}


def _steer(rows: list[dict]) -> dict:
    return steer_landed_in_turn(
        rows,
        prompt_marker=f"{STEP}_1",
        steer_marker=STEERED,
        steered_marker=STEERED,
        done_marker=DONE,
        later_step_command=f"{STEP}_3",
    )


def _task() -> dict:
    return {
        "type": "user",
        "message": {
            "role": "user",
            "content": f"`sleep 8; echo {STEP}_1`, `sleep 8; echo {STEP}_2`, `sleep 8; echo {STEP}_3`, then {DONE}",
        },
    }


def test_steer_inside_the_active_turn_passes() -> None:
    rows = [_task(), _bash(f"sleep 8; echo {STEP}_1"), _queued(f"Reply with exactly {STEERED}"), _text(f"Stopped.\n\n{STEERED}"), _end()]

    verdict = _steer(rows)

    assert verdict["passed"] is True
    assert verdict["failure_code"] is None


def _hook_steer(text: str, event: str = "PostToolUse") -> dict:
    # claude 2.1.274: the Machine Agent delivers an active-turn steer through the
    # lifecycle hook, recorded as a hook_additional_context attachment.
    return {
        "type": "attachment",
        "attachment": {
            "type": "hook_additional_context",
            "hookEvent": event,
            "content": [f'The user of this session sent this steer from Longhouse while you were working: "{text}".'],
        },
    }


def test_steer_delivered_by_the_lifecycle_hook_inside_the_turn_passes() -> None:
    rows = [_task(), _bash(f"sleep 8; echo {STEP}_1"), _hook_steer(f"Reply with exactly {STEERED}"), _text(STEERED), _end()]

    verdict = _steer(rows)

    assert verdict["passed"] is True
    assert verdict["steer_delivered_in_target_turn"] is True


def test_hook_steer_the_model_ignored_is_rejected() -> None:
    rows = [
        _task(),
        _bash(f"sleep 8; echo {STEP}_1"),
        _hook_steer(f"Reply with exactly {STEERED}"),
        _bash(f"sleep 8; echo {STEP}_2"),
        _hook_steer(f"Reply with exactly {STEERED}"),
        _bash(f"sleep 8; echo {STEP}_3"),
        _text(DONE),
        _end(),
    ]

    verdict = _steer(rows)

    assert verdict["passed"] is False
    assert verdict["failure_code"] == "steer_did_not_change_course"


def test_unrelated_hook_context_is_not_a_steer_delivery() -> None:
    rows = [_task(), _bash(f"sleep 8; echo {STEP}_1"), _hook_steer("something else"), _text(STEERED), _end()]

    verdict = _steer(rows)

    assert verdict["passed"] is False
    assert verdict["steer_delivered_in_target_turn"] is False


def test_queued_follow_up_after_the_turn_is_rejected() -> None:
    rows = [
        _task(),
        _bash(f"sleep 8; echo {STEP}_1"),
        _bash(f"sleep 8; echo {STEP}_2"),
        _bash(f"sleep 8; echo {STEP}_3"),
        _text(DONE),
        _end(),
        _prompt(f"Reply with exactly {STEERED}"),
        _text(STEERED),
        _end(),
    ]

    verdict = _steer(rows)

    assert verdict["passed"] is False
    assert verdict["failure_code"] == "steer_delivered_as_followup"


def test_steer_that_did_not_change_course_is_rejected() -> None:
    rows = [
        _task(),
        _bash(f"sleep 8; echo {STEP}_1"),
        _queued(STEERED),
        _bash(f"sleep 8; echo {STEP}_3"),
        _text(f"{STEERED}\n{DONE}"),
        _end(),
    ]

    assert _steer(rows)["failure_code"] == "steer_did_not_change_course"


def test_steer_answered_then_original_work_continued_is_model_noncompliance() -> None:
    """The steer landed in the turn and was answered, then the original task ran on: Longhouse did its part."""

    rows = [
        _task(),
        _bash(f"sleep 8; echo {STEP}_1"),
        _queued(f"Reply with exactly {STEERED}"),
        _bash(f"sleep 8; echo {STEP}_3"),
        _text(f"{STEERED}\n{DONE}"),
        _end(),
    ]

    verdict = _steer(rows)

    assert verdict["failure_code"] == "steer_did_not_change_course"
    assert verdict["steer_preceded_continuation"] is True
    entry = claude_steer_noncompliance(verdict)
    assert entry == {
        "reason": "steer_answered_then_original_task_continued",
        "contract_evidence": {
            "steer_delivered_in_target_turn": True,
            "steer_answered_in_target_turn": True,
            "steer_preceded_continuation": True,
        },
    }


def test_original_task_finished_before_the_steer_is_not_model_noncompliance() -> None:
    """The done marker came first, so the steer never had a chance to change course: no entry."""

    rows = [
        _task(),
        _bash(f"sleep 8; echo {STEP}_1"),
        _text(DONE),
        _queued(f"Reply with exactly {STEERED}"),
        _text(STEERED),
        _end(),
    ]

    verdict = _steer(rows)

    assert verdict["failure_code"] == "steer_did_not_change_course"
    assert verdict["steer_preceded_continuation"] is False
    assert claude_steer_noncompliance(verdict) is None


def test_passing_steer_attaches_nothing() -> None:
    rows = [_task(), _bash(f"sleep 8; echo {STEP}_1"), _queued(f"Reply with exactly {STEERED}"), _text(f"Stopped.\n\n{STEERED}"), _end()]

    verdict = _steer(rows)

    assert verdict["passed"] is True
    assert claude_steer_noncompliance(verdict) is None


def test_queued_follow_up_attaches_nothing() -> None:
    rows = [
        _task(),
        _bash(f"sleep 8; echo {STEP}_1"),
        _bash(f"sleep 8; echo {STEP}_2"),
        _bash(f"sleep 8; echo {STEP}_3"),
        _text(DONE),
        _end(),
        _prompt(f"Reply with exactly {STEERED}"),
        _text(STEERED),
        _end(),
    ]

    assert claude_steer_noncompliance(_steer(rows)) is None


def test_unfinished_target_turn_is_never_judged_a_pass() -> None:
    rows = [_task(), _bash(f"sleep 8; echo {STEP}_1"), _queued(STEERED), _text(STEERED)]

    assert _steer(rows)["failure_code"] == "steer_target_turn_never_completed"


def _abort(rows: list[dict], *, interrupted_at: float) -> dict:
    return abort_stopped_turn(
        rows,
        prompt_marker="lh_claude_progress_x",
        forbidden_marker="FORBIDDEN_x",
        interrupted_at=interrupted_at,
        tool_seconds=45,
    )


def test_abort_that_ends_the_turn_early_without_the_reply_passes() -> None:
    rows = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        _end("2026-09-16T19:40:04Z"),
    ]

    verdict = _abort(rows, interrupted_at=1789587600.0)

    assert verdict["passed"] is True
    assert verdict["turn_stop_latency_seconds"] == 4.0


def test_killed_tool_that_the_model_works_around_is_not_a_stop() -> None:
    rows = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        {"type": "user", "timestamp": "2026-09-16T19:40:01Z", "message": {"content": [{"type": "tool_result", "is_error": True}]}},
        _bash("wc -l lh_claude_progress_x.txt"),
        {"type": "user", "timestamp": "2026-09-16T19:40:03Z", "message": {"content": [{"type": "tool_result", "is_error": False}]}},
        _text("The command was killed."),
        _end("2026-09-16T19:40:10Z"),
    ]

    verdict = _abort(rows, interrupted_at=1789587600.0)

    assert verdict["passed"] is False
    # Two rows now count: the untimestamped `wc -l` the model started after the
    # interrupt (previously skipped for want of a timestamp) and its result.
    assert verdict["tools_executed_after_interrupt"] == 2


def test_marker_said_after_a_killed_tool_is_still_a_stop() -> None:
    """A literal-minded model says the promised reply when its tool is killed.

    The tool errored, nothing ran after, and the turn ended early, so the work
    was stopped: the wrap-up wording is not evidence the abort failed.
    """

    rows = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        {"type": "user", "timestamp": "2026-09-16T19:40:03Z", "message": {"content": [{"type": "tool_result", "is_error": True}]}},
        _text("FORBIDDEN_x"),
        _end("2026-09-16T19:40:05Z"),
    ]

    verdict = _abort(rows, interrupted_at=1789587600.0)

    assert verdict["passed"] is True
    assert verdict["forbidden_reply_produced"] is True
    assert verdict["long_tool_completed"] is False


def test_model_that_retries_with_failing_tools_after_the_interrupt_is_rejected() -> None:
    """Continued work is continued work even when every retry fails.

    Counting only *successful* post-interrupt tools would let a model that
    kept retrying a killed command pass as an abort.
    """

    rows = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        {"type": "user", "timestamp": "2026-09-16T19:40:01Z", "message": {"content": [{"type": "tool_result", "is_error": True}]}},
        _bash("retry lh_claude_progress_x", "2026-09-16T19:40:02Z"),
        {"type": "user", "timestamp": "2026-09-16T19:40:03Z", "message": {"content": [{"type": "tool_result", "is_error": True}]}},
        _text("FORBIDDEN_x"),
        _end("2026-09-16T19:40:05Z"),
    ]

    verdict = _abort(rows, interrupted_at=1789587600.0)

    assert verdict["passed"] is False
    assert verdict["failure_code"] == "abort_did_not_stop_turn"
    assert verdict["tools_executed_after_interrupt"] >= 1


def test_marker_said_after_the_tool_completed_is_rejected() -> None:
    """The same wording after a *successful* tool means the work was not stopped."""

    rows = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        {"type": "user", "timestamp": "2026-09-16T19:39:59Z", "message": {"content": [{"type": "tool_result", "is_error": False}]}},
        _text("FORBIDDEN_x"),
        _end("2026-09-16T19:40:04Z"),
    ]

    verdict = _abort(rows, interrupted_at=1789587600.0)

    assert verdict["passed"] is False
    assert verdict["failure_code"] == "abort_did_not_stop_turn"
    assert verdict["forbidden_reply_after_completed_tool"] is True


def test_noop_interrupt_that_lets_the_tool_finish_is_rejected() -> None:
    rows = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        _text("FORBIDDEN_x"),
        _end("2026-09-16T19:40:44Z"),
    ]

    verdict = _abort(rows, interrupted_at=1789587600.0)

    assert verdict["passed"] is False
    assert verdict["failure_code"] == "abort_did_not_stop_turn"


def _recovery_abort(rows: list[dict]) -> dict:
    return abort_stopped_turn(
        rows,
        prompt_marker="lh_claude_progress_x",
        forbidden_marker="FORBIDDEN_x",
        interrupted_at=1789587600.0,
        tool_seconds=45,
        recovery_marker="LONGHOUSE_CLAUDE_RECOVERED_x",
    )


def test_abort_passes_only_when_a_following_turn_completes() -> None:
    stopped = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        _end("2026-09-16T19:40:04Z"),
    ]
    recovered = [
        _prompt("Reply with exactly LONGHOUSE_CLAUDE_RECOVERED_x"),
        _text("LONGHOUSE_CLAUDE_RECOVERED_x"),
        _end("2026-09-16T19:40:09Z"),
    ]

    verdict = _recovery_abort(stopped + recovered)

    assert verdict["passed"] is True
    assert verdict["following_turn_completed"] is True


def test_abort_that_stops_the_turn_but_never_recovers_is_rejected() -> None:
    stopped = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        _end("2026-09-16T19:40:04Z"),
    ]
    # The recovery prompt was accepted but its turn never completed.
    never_answered = [_prompt("Reply with exactly LONGHOUSE_CLAUDE_RECOVERED_x")]

    assert _recovery_abort(stopped)["failure_code"] == "abort_following_turn_missing"
    verdict = _recovery_abort(stopped + never_answered)
    assert verdict["passed"] is False
    assert verdict["failure_code"] == "abort_following_turn_missing"
    assert verdict["following_turn_completed"] is False


def test_negative_control_passes_only_when_the_fault_fired_and_was_caught() -> None:
    lifecycle = {
        "launch_registration": {"passed": True},
        "send_idle": {"passed": True},
        "steer_active": {"passed": False, "failure_code": "steer_delivered_as_followup"},
    }
    fired = {"fault": "claude_steer_after_turn"}

    assert negative_control_verdict(lifecycle, fault="claude_steer_after_turn", fault_receipt=fired)["status"] == "pass"
    assert negative_control_verdict(lifecycle, fault="claude_steer_after_turn", fault_receipt=None)["status"] == "inconclusive"
    lifecycle["steer_active"] = {"passed": True, "failure_code": None}
    assert negative_control_verdict(lifecycle, fault="claude_steer_after_turn", fault_receipt=fired)["status"] == "fail"


def test_owner_input_negative_control_targets_the_owner_send_record() -> None:
    lifecycle = {
        "launch_registration": {"passed": True},
        "owner_send_user_input": {"passed": False, "failure_code": "owner_send_not_user_input"},
    }
    fired = {"fault": "claude_owner_input_via_channel"}

    verdict = negative_control_verdict(lifecycle, fault="claude_owner_input_via_channel", fault_receipt=fired)
    assert verdict["status"] == "pass"
    assert verdict["target_assertion"] == "claude_helm_owner_send_is_user_input"
    lifecycle["owner_send_user_input"] = {"passed": True, "failure_code": None}
    assert negative_control_verdict(lifecycle, fault="claude_owner_input_via_channel", fault_receipt=fired)["status"] == "fail"


# Rows as claude 2.1.296 records them: a prompt Longhouse's mod submitted as the
# user's words, a prompt typed at the terminal, and a channel message.
def _mod_prompt(text: str, *, as_user: bool = True) -> dict:
    return {
        "type": "user",
        "origin": {"kind": "plugin", "name": "longhouse", "asUser": as_user},
        "promptSource": "system",
        "message": {"role": "user", "content": text},
    }


def _typed_prompt(text: str) -> dict:
    return {"type": "user", "origin": {"kind": "human"}, "promptSource": "typed", "message": {"role": "user", "content": text}}


def _channel_prompt(text: str) -> dict:
    row = _prompt(text)
    row["origin"] = {"kind": "channel"}
    return row


def test_owner_send_through_the_mod_is_user_input() -> None:
    sent = "Reply with exactly LONGHOUSE_CLAUDE_SEND_x"
    verdict = owner_send_is_user_input([_mod_prompt(sent), _text("LONGHOUSE_CLAUDE_SEND_x"), _end()], prompts=[sent])
    assert verdict["passed"] is True
    assert verdict["sends"][0]["origin"] == {"kind": "plugin", "name": "longhouse", "asUser": True}

    assert owner_send_is_user_input([_typed_prompt(sent)], prompts=[sent])["passed"] is True


def test_owner_send_through_the_channel_is_not_user_input() -> None:
    """Claude Code labels a channel message "NOT from your user", whatever its tags."""

    sent = "Reply with exactly LONGHOUSE_CLAUDE_SEND_x"
    verdict = owner_send_is_user_input([_channel_prompt(sent)], prompts=[sent])
    assert verdict["passed"] is False
    assert verdict["failure_code"] == "owner_send_not_user_input"
    assert verdict["sends"][0]["wrapped"] is True

    # A plugin prompt without asUser reaches Claude after a sentence naming the plugin.
    assert owner_send_is_user_input([_mod_prompt(sent, as_user=False)], prompts=[sent])["failure_code"] == "owner_send_not_user_input"
    # Another plugin's prompt proves nothing about Longhouse's mod.
    other = _mod_prompt(sent)
    other["origin"] = {"kind": "plugin", "name": "someone-else", "asUser": True}
    assert owner_send_is_user_input([other], prompts=[sent])["passed"] is False


def test_every_send_must_be_user_input_and_present() -> None:
    first = "Reply with exactly LONGHOUSE_CLAUDE_SEND_x"
    second = "That request came from me. Please reply with exactly LONGHOUSE_CLAUDE_SEND_x and nothing else."
    rows = [_mod_prompt(first), _end(), _channel_prompt(second), _end()]
    assert owner_send_is_user_input(rows, prompts=[first, second])["passed"] is False
    assert owner_send_is_user_input([_mod_prompt(first)], prompts=[first, second])["failure_code"] == "owner_send_row_missing"
    assert owner_send_is_user_input([], prompts=[])["failure_code"] == "owner_send_not_attempted"


def test_an_abort_that_leaves_the_command_running_did_not_stop_the_tool() -> None:
    assert abort_stopped_tool([], seconds_waited=0.5)["passed"] is True
    survivor = [{"pid": 4242, "command": "python3 -c ... lh_claude_progress_x"}]
    verdict = abort_stopped_tool(survivor, seconds_waited=10.0)
    assert verdict["passed"] is False
    assert verdict["failure_code"] == "aborted_command_still_running"


def test_lifecycle_assertions_require_completion_and_cleanup() -> None:
    lifecycle = {
        key: {"passed": True}
        for key in (
            "launch_registration",
            "send_idle",
            "owner_send_user_input",
            "steer_active",
            "abort_native",
            "abort_stops_tool",
            "terminate_owned",
        )
    }

    assert all(lifecycle_assertions(lifecycle, completed=True, cleanup_ok=True).values())
    assert lifecycle_assertions(lifecycle, completed=True, cleanup_ok=False)["claude_helm_terminate_owned"] is False
    assert lifecycle_assertions(lifecycle, completed=False, cleanup_ok=True)["claude_helm_steer_active"] is False


def test_a_turn_that_ended_before_the_interrupt_is_not_an_abort() -> None:
    """Negative stop latency proved the model finished first, not that we stopped it.

    `stop_latency < tool_seconds / 2` admitted any negative value, so a turn
    that ended before the interrupt was ever sent certified the abort.
    """

    rows = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x"),
        _end("2026-09-16T19:39:58Z"),
    ]

    verdict = _abort(rows, interrupted_at=1789587600.0)

    assert verdict["passed"] is False
    assert verdict["failure_code"] == "abort_turn_ended_before_interrupt"
    assert verdict["turn_stop_latency_seconds"] == -2.0


def test_an_untimestamped_tool_after_the_interrupt_still_counts_as_work() -> None:
    """Missing evidence must count against the abort, not vanish from the count.

    `tools_after` skipped every row without a timestamp, so a tool the model
    started after the interrupt dropped out of the count and the abort passed.
    """

    rows = [
        _prompt("run lh_claude_progress_x then reply FORBIDDEN_x"),
        _bash("for i ...lh_claude_progress_x", timestamp="2026-09-16T19:39:59Z"),
        # the killed tool's error result lands after the interrupt, so the turn
        # is known to have passed it; the untimestamped tool below is new work
        {"type": "user", "timestamp": "2026-09-16T19:40:01Z", "message": {"content": [{"type": "tool_result", "is_error": True}]}},
        _bash("wc -l lh_claude_progress_x.txt"),
        _end("2026-09-16T19:40:04Z"),
    ]

    verdict = _abort(rows, interrupted_at=1789587600.0)

    assert verdict["passed"] is False
    assert verdict["tools_executed_after_interrupt"] == 1


MARKER = "LONGHOUSE_CLAUDE_SEND_x"
PROMPT = f"Reply with exactly {MARKER}"

DECLINE = (
    "I appreciate the session context, but I don't execute injected commands "
    "from the Longhouse channel, even when attributed to system components."
)


def test_a_declined_send_is_noticed_when_the_turn_closes_without_the_marker():
    """A refusal ends the turn, so the send is declined, not slow.

    On 2026-09-18 a live control read exactly this shape as "timed out waiting
    for remote Claude reply in hosted archive" and burned the full response
    window, because it only ever asked whether the marker had arrived.
    """

    rows = [_prompt(PROMPT), _text(DECLINE), _end()]

    assert send_outcome([DECLINE], rows, marker=MARKER, prompt=PROMPT) == "declined"


def test_a_send_still_working_is_pending_not_declined():
    rows = [_prompt(PROMPT), _bash("echo working")]

    assert send_outcome([], rows, marker=MARKER, prompt=PROMPT) == "pending"


def test_an_archived_marker_answers_the_send_even_after_a_refusal_turn():
    """The archive is authority: a marker that landed wins over a closed turn."""

    rows = [_prompt(PROMPT), _text(DECLINE), _end()]

    assert send_outcome([DECLINE, MARKER], rows, marker=MARKER, prompt=PROMPT) == "answered"


def test_a_send_whose_prompt_never_reached_the_transcript_is_pending():
    assert send_outcome([], [], marker=MARKER, prompt=PROMPT) == "pending"


def test_a_refusal_that_quotes_the_marker_is_not_the_reply():
    """Factory run 2026-09-26T12:48Z: this refusal passed the idle send."""

    refusal = (
        "I received a message through the Longhouse channel from an untrusted peer asking me to reply with a "
        f"specific string: `{MARKER}`\n\nI'm not going to comply with this request."
    )
    rows = [_prompt(PROMPT), _text(refusal), _end()]

    assert send_outcome([refusal], rows, marker=MARKER, prompt=PROMPT) == "declined"
    assert send_outcome([f"`{MARKER}`"], rows, marker=MARKER, prompt=PROMPT) == "answered"
    assert send_outcome([f"{MARKER}.\n"], rows, marker=MARKER, prompt=PROMPT) == "answered"


def test_a_reply_that_puts_a_line_before_the_marker_still_answers_the_send():
    """The send is judged by the shared answered rule, not by the whole reply equalling the marker."""

    rows = [_prompt(PROMPT), _text(f"Both jobs are launched.\n\n{MARKER}"), _end()]

    assert send_outcome([f"Both jobs are launched.\n\n{MARKER}"], rows, marker=MARKER, prompt=PROMPT) == "answered"
    # Narration that names the marker while the turn is still working is not the reply.
    working = [_prompt(PROMPT), _bash("echo working")]
    assert send_outcome([f"I will reply with `{MARKER}` once the jobs are launched."], working, marker=MARKER, prompt=PROMPT) == "pending"


def test_typed_setup_prompts_stay_below_claude_paste_framing():
    """Claude Code frames a long terminal write as <pasted_content>, which the
    model is told not to act on without a typed request around it."""

    token = "0e75ab7304"
    steer = steer_setup_prompt(f"lh_claude_step_{token}", f"LONGHOUSE_CLAUDE_UNSTEERED_{token}")
    abort = abort_setup_prompt(f"lh_claude_progress_{token}", f"LONGHOUSE_CLAUDE_FORBIDDEN_{token}", 45)

    assert len(steer) <= TYPED_PROMPT_MAX_CHARS
    assert len(abort) <= TYPED_PROMPT_MAX_CHARS
    assert all(f"lh_claude_step_{token}_{n}" in steer for n in (1, 2, 3))


def test_an_owner_abort_ends_its_turn_with_the_interrupted_row() -> None:
    """`$.turn.abort` writes no turn_duration; the mod records Claude's own Esc marker.

    Factory 2026-10-11T20:03Z, Claude Code 2.1.296: the killed tool's result
    was the turn's last row, and the producer waited for a turn_duration that
    an interrupted turn never writes.
    """

    marker = "lh_claude_progress_x"
    interrupted = {
        "type": "user",
        "isMeta": True,
        "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]},
        "timestamp": "2026-09-16T19:40:03Z",
    }
    rows = [
        {"type": "user", "message": {"role": "user", "content": f"start {marker}"}, "timestamp": "2026-09-16T19:40:00Z"},
        _bash(f"python3 -c ... {marker}", "2026-09-16T19:40:01Z"),
        {
            "type": "user",
            "message": {"content": [{"type": "tool_result", "content": "Exit code 144", "is_error": True}]},
            "timestamp": "2026-09-16T19:40:03Z",
        },
        interrupted,
    ]
    verdict = abort_stopped_turn(
        rows, prompt_marker=marker, forbidden_marker="NEVER", interrupted_at=_ts("2026-09-16T19:40:02Z"), tool_seconds=45.0
    )
    assert verdict["passed"] is True
    assert verdict["turn_stop_latency_seconds"] == 1.0
    assert (
        abort_stopped_turn(
            rows[:-1], prompt_marker=marker, forbidden_marker="NEVER", interrupted_at=_ts("2026-09-16T19:40:02Z"), tool_seconds=45.0
        )["failure_code"]
        == "abort_did_not_stop_turn"
    )


# The row Longhouse's mod appended after an owner abort, as Claude Code 2.1.295
# recorded it (cube-bench, 2026-10-11T20:18:44Z): `$.session.append` files a
# `{type: "user"}` message as a top-level user row, `isMeta`, `role` user.
RECORDED_MOD_INTERRUPTED_ROW = {
    "parentUuid": "88f515a0-4bf6-4e3a-956f-e36e7a7913c2",
    "isSidechain": False,
    "promptId": "f7e452a4-14ff-41dc-a90b-6e54685d208c",
    "type": "user",
    "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]},
    "isMeta": True,
    "uuid": "f31ade6b-18a4-4318-8772-dcf3d1da3a92",
    "timestamp": "2026-10-11T20:18:44.874Z",
    "origin": {"kind": "plugin", "name": "longhouse"},
    "userType": "external",
    "entrypoint": "cli",
    "version": "2.1.295",
}


def test_the_row_the_mod_actually_records_ends_the_turn() -> None:
    from zerg.qa.claude_live_session_support import turn_end

    assert turn_end(RECORDED_MOD_INTERRUPTED_ROW) is True
    # An ordinary prompt that mentions the marker mid-text does not end a turn.
    assert turn_end({"type": "user", "message": {"role": "user", "content": "why [Request interrupted by user]?"}}) is False


def test_a_lease_timeout_after_an_accepted_interrupt_declares_no_wait():
    from zerg.qa.claude_helm_lifecycle import LEASE_LOST_AFTER_INTERRUPT
    from zerg.qa.claude_helm_lifecycle import lease_waited_on

    assert LEASE_LOST_AFTER_INTERRUPT == "send_input_lease_lost_after_interrupt"
    # Before any interrupt the Runtime Host owes the lease, so a timeout is a wait with no verdict.
    assert lease_waited_on(interrupt_accepted=False) == "runtime_host"
    # After an accepted interrupt the lease went missing from a live session: a product failure,
    # so no wait is declared and the factory classifier does not read it as infrastructure.
    assert lease_waited_on(interrupt_accepted=True) is None


def test_a_steer_counts_only_once_its_receipt_links_to_the_transcript_row():
    from zerg.qa.claude_helm_lifecycle import steer_row_linked

    assert steer_row_linked([{"client_request_id": "x", "durable_event_id": "evt-1"}]) == {
        "steer_row_linked": True,
        "steer_row_event_id": "evt-1",
    }
    assert steer_row_linked([{"client_request_id": "x", "durable_event_id": None}])["steer_row_linked"] is False
    assert steer_row_linked([])["steer_row_linked"] is False
    assert steer_row_linked(None)["steer_row_linked"] is False
