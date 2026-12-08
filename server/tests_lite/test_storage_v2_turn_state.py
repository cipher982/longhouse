"""The current turn's start and running calls, folded from sealed render objects."""

from __future__ import annotations

from datetime import UTC
from datetime import datetime

from zerg.services.session_state_facts_projector import project_turn_facts
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.turn_state import EMPTY_TURN_STATE
from zerg.storage_v2.turn_state import encode_turn_json
from zerg.storage_v2.turn_state import fold_turn_state
from zerg.storage_v2.turn_state import fold_turn_tails
from zerg.storage_v2.turn_state import turn_tail
from zerg.storage_v2.turn_state import validate_turn_tail

T0 = 1_700_000_000_000_000
_position = iter(range(1_000_000))


def _record(role: str, *, at: int, **fields) -> RenderRecord:
    position = next(_position)
    return RenderRecord(
        event_id=f"e{position}",
        order_time_us=T0 + at,
        source_position=position,
        event_subordinal=0,
        role=role,
        **fields,
    )


def _user(at: int, text: str = "Fix the build") -> RenderRecord:
    return _record("user", at=at, content_text=text, interaction_kind="durable_user_message")


def _call(at: int, call_id: str, tool: str = "Bash", tool_input: object | None = None) -> RenderRecord:
    return _record("assistant", at=at, tool_name=tool, tool_call_id=call_id, tool_input_json=tool_input)


def _result(at: int, call_id: str) -> RenderRecord:
    return _record("tool", at=at, tool_call_id=call_id, tool_output_text="ok")


def _say(at: int, text: str = "Looking at the failure") -> RenderRecord:
    return _record("assistant", at=at, content_text=text)


def _served(*objects: tuple[RenderRecord, ...]):
    state = fold_turn_tails(turn_tail("claude", records) for records in objects)
    return project_turn_facts(encode_turn_json(state))


def test_parallel_calls_count_until_their_results_arrive_across_objects():
    turn = _served(
        (_user(0), _say(1), _call(2, "a", tool_input={"command": "make test", "description": "Run the tests"}), _call(3, "b", "Read")),
        (_result(4, "a"),),
    )
    assert turn.started_at == datetime.fromtimestamp(T0 / 1_000_000, tz=UTC)
    assert turn.active_call_count == 1
    assert turn.lead_call is not None
    assert (turn.lead_call.tool_call_id, turn.lead_call.status) == ("b", "Reading files")

    both = _served((_user(0), _call(2, "a", tool_input={"command": "make test", "description": "Run the tests"}), _call(3, "b", "Read")))
    assert both.active_call_count == 2
    assert both.lead_call.headline == "Run the tests"
    assert both.lead_call.status == "Running a command"


def test_a_call_the_model_moved_past_is_history():
    """A call with no result is not running once the model speaks after it."""
    turn = _served((_user(0), _call(1, "lost"), _say(2, "That hung, trying another way"), _call(3, "next")))
    assert turn.active_call_count == 1
    assert turn.lead_call.tool_call_id == "next"


def test_a_new_user_turn_restarts_the_clock_and_clears_running_calls():
    turn = _served((_user(0), _call(1, "a")), (_user(10, "Stop, do this instead"),))
    assert turn.started_at == datetime.fromtimestamp((T0 + 10) / 1_000_000, tz=UTC)
    assert turn.active_call_count == 0
    assert turn.lead_call is None


def test_a_turn_end_clears_running_calls_but_keeps_the_turn_start():
    turn = _served((_user(0), _call(1, "a")), (_record("assistant", at=2, item={"kind": "turn_end", "end_reason": "interrupted"}),))
    assert turn.active_call_count == 0
    assert turn.started_at is not None


def test_notifications_and_abandoned_prompts_are_not_turns():
    turn = _served(
        (
            _user(0),
            _call(1, "a"),
            _record("user", at=2, content_text="Background task finished", interaction_kind="provider_notification"),
            _record("user", at=3, content_text="an edited-away prompt", branch_kind="abandoned"),
        )
    )
    assert turn.started_at == datetime.fromtimestamp(T0 / 1_000_000, tz=UTC)
    assert turn.active_call_count == 1


def test_history_sealed_before_tails_reads_unknown_until_the_next_prompt():
    unknown = fold_turn_state({"turn_at_us": T0, "open": []}, None)
    assert unknown == {"turn_at_us": T0, "open": None}
    served = project_turn_facts(encode_turn_json(unknown))
    assert served.active_call_count is None
    # A result for an unknown call cannot make the running set known...
    still = fold_turn_state(unknown, turn_tail("claude", (_result(5, "x"),)))
    assert still["open"] is None
    # ...a prompt can.
    known = fold_turn_state(still, turn_tail("claude", (_user(6), _call(7, "y"))))
    assert [call["id"] for call in known["open"]] == ["y"]


def test_a_fresh_session_starts_from_a_known_empty_turn():
    state = fold_turn_state(EMPTY_TURN_STATE, turn_tail("claude", (_say(1),)))
    assert state == {"turn_at_us": None, "open": []}


def test_the_catalog_accepts_only_the_tail_shape_it_folds():
    tail = turn_tail("claude", (_user(0), _call(1, "a")))
    assert validate_turn_tail(tail) is not None
    assert validate_turn_tail({**tail, "extra": 1}) is None
    assert validate_turn_tail({**tail, "open": [{"id": "a"}]}) is None
    assert validate_turn_tail(None) is None


def test_an_oversized_state_still_encodes_as_valid_bounded_json():
    import json

    from zerg.storage_v2.turn_state import MAX_TURN_JSON_BYTES

    calls = [{"id": f"c{n}" + "x" * 250, "tool": "t" * 255, "at_us": n, "intent": "é" * 160} for n in range(64)]
    encoded = encode_turn_json({"turn_at_us": T0, "open": calls})
    assert len(encoded.encode("utf-8")) <= MAX_TURN_JSON_BYTES
    decoded = json.loads(encoded)
    assert decoded["turn_at_us"] == T0 and decoded["open"]


def _turn_end(at: int) -> RenderRecord:
    return _record("assistant", at=at, item={"kind": "turn_end"})


def _wake(at: int) -> RenderRecord:
    return _record("system", at=at, content_text="Background task completed", interaction_kind="provider_notification")


def _at(offset: int) -> datetime:
    return datetime.fromtimestamp((T0 + offset) / 1_000_000, tz=UTC)


def test_a_background_task_wake_after_a_turn_end_starts_a_new_turn():
    """The clock measures the wake, not the prompt from the turn before it."""
    same_object = _served((_user(0), _say(1), _turn_end(2), _wake(10), _say(11), _call(12, "a")))
    assert same_object.started_at == _at(10)
    assert same_object.active_call_count == 1

    across_objects = _served((_user(0), _say(1), _turn_end(2)), (_wake(10),), (_say(11),))
    assert across_objects.started_at == _at(10)

    wake_and_reply_together = _served((_user(0), _turn_end(2)), (_wake(10), _say(11)))
    assert wake_and_reply_together.started_at == _at(10)


def test_a_notification_inside_a_running_turn_does_not_restart_it():
    turn = _served((_user(0), _call(1, "a")), (_wake(5), _say(6)))
    assert turn.started_at == _at(0)


def test_a_sealed_wake_counts_only_while_the_model_is_working():
    state = fold_turn_tails(turn_tail("claude", records) for records in ((_user(0), _turn_end(2)), (_wake(10),)))
    assert state["ended"] is True and state["wake_at_us"] == T0 + 10
    assert project_turn_facts(encode_turn_json(state), activity_state="idle").started_at == _at(0)
    assert project_turn_facts(encode_turn_json(state), activity_state="thinking").started_at == _at(10)


def test_a_prompt_after_a_wake_restarts_the_clock_again():
    turn = _served((_user(0), _turn_end(2), _wake(10), _say(11), _turn_end(12)), (_user(20),))
    assert turn.started_at == _at(20)


def test_tails_sealed_before_wake_tracking_still_validate_and_fold():
    tail = turn_tail("claude", (_user(0), _call(1, "a")))
    legacy = {key: tail[key] for key in ("turn_at_us", "cleared", "open", "closed")}
    assert validate_turn_tail(legacy) is not None
    state = fold_turn_state({"turn_at_us": T0, "open": [], "ended": True}, legacy)
    assert state["turn_at_us"] == T0 and state["ended"] is True
