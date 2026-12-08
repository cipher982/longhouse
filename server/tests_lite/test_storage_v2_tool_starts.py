"""Provisional OMP tool starts: the complete call replaces them, a later batch finishes them."""

from __future__ import annotations

from types import SimpleNamespace

from zerg.storage_v2.render_objects import _validate_item
from zerg.storage_v2.tool_starts import later_batch_closes
from zerg.storage_v2.tool_starts import running_tool_start_call_ids
from zerg.storage_v2.tool_starts import superseded_tool_start_ids
from zerg.storage_v2.turn_state import fold_turn_tails
from zerg.storage_v2.turn_state import turn_tail

START = {"kind": "tool_start"}


def _wire(event_id: str, role: str, *, call_id: str | None = None, tool: str | None = "bash", item=None) -> dict:
    return {"event_id": event_id, "role": role, "tool_name": tool, "tool_call_id": call_id, "item": item}


def test_a_start_gives_way_only_to_a_complete_call_with_its_id():
    events = [
        _wire("s1", "assistant", call_id="0_tool_a", item=START),
        _wire("s2", "assistant", call_id="1_tool_a", item=START),
        _wire("think", "system", tool=None),
        _wire("c1", "assistant", call_id="0_tool_a"),
        # A result row with the other id does not complete the call row.
        _wire("r2", "tool", call_id="1_tool_a"),
    ]
    assert superseded_tool_start_ids(events) == {"s1"}


def test_only_the_newest_batch_of_starts_can_be_running():
    events = [
        _wire("u", "user", tool=None),
        _wire("s1", "assistant", call_id="0_tool_a", item=START),
        _wire("s2", "assistant", call_id="0_tool_b", item=START),
        _wire("s3", "assistant", call_id="1_tool_b", item=START),
        _wire("note", "system", tool=None),
    ]
    assert running_tool_start_call_ids(events) == {"0_tool_b", "1_tool_b"}
    # Anything the turn writes after the starts finishes them all.
    assert running_tool_start_call_ids([*events, _wire("final", "assistant", tool=None)]) == set()
    # An unbatched id is a batch of one.
    assert running_tool_start_call_ids(
        [_wire("x", "assistant", call_id="call-1", item=START), _wire("y", "assistant", call_id="call-2", item=START)]
    ) == {"call-2"}


def test_batches_close_only_batched_ids():
    assert later_batch_closes("0_tool_a", "0_tool_b")
    assert not later_batch_closes("0_tool_a", "1_tool_a")
    assert not later_batch_closes("toolu_123", "0_tool_b")
    assert not later_batch_closes("0_tool_a", "call_9")


def _record(event_id: str, role: str, at_us: int, *, call_id: str | None = None, tool: str | None = "bash", item=None):
    return SimpleNamespace(
        event_id=event_id,
        role=role,
        order_time_us=at_us,
        tool_name=tool,
        tool_call_id=call_id,
        tool_input_json=None,
        item=item,
        branch_kind=None,
        content_text=None,
        interaction_kind=None,
    )


def test_turn_state_keeps_only_the_newest_start_batch_open_across_objects():
    first = turn_tail(
        "omp",
        [
            _record("s1", "assistant", 1, call_id="0_tool_a", item=START),
            _record("s2", "assistant", 2, call_id="1_tool_a", item=START),
            _record("s3", "assistant", 3, call_id="0_tool_b", item=START),
        ],
    )
    assert [call["id"] for call in first["open"]] == ["0_tool_b"]
    second = turn_tail("omp", [_record("s4", "assistant", 4, call_id="0_tool_c", item=START)])
    folded = fold_turn_tails([first, second])
    assert [call["id"] for call in folded["open"]] == ["0_tool_c"]


def test_render_records_accept_the_tool_start_kind():
    _validate_item({"kind": "tool_start"})
    _validate_item({"kind": "tool_start", "intent": "Run the tests"})


def test_render_records_accept_a_send_id_and_refuse_a_malformed_one():
    import pytest

    from zerg.storage_v2.render_objects import RenderObjectValidationError

    _validate_item({"input_id": "web-e12705db-00d4-4fc2-b9fc-c560a48664d8"})
    _validate_item({"input_id": "wake:f9ffc4b1:2"})
    for bad in ("", "a b", "x]", "y" * 129):
        with pytest.raises(RenderObjectValidationError):
            _validate_item({"input_id": bad})
