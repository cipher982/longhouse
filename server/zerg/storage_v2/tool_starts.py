"""Provisional tool-call rows (`item.kind == "tool_start"`), shared by every reader of render records.

OMP writes a `tool_execution_start` record when a tool starts, but a
Cursor-backed turn saves its assistant message, with every tool call in it,
only when the turn ends. The parser turns each start into a provisional call
row so the timeline shows the tools while the turn runs. Its arguments are a
trimmed summary, so once the final message lands, the complete call row with
the same `tool_call_id` replaces it.

The start record says nothing about when the tool finished. Cursor issues its
calls in batches (`<n>_tool_<batch>` ids) and starts a batch only after the
previous one returned, so a start from a later batch means the earlier ones
are done.
"""

from __future__ import annotations

import re
from collections.abc import Iterable
from collections.abc import Mapping

TOOL_START = "tool_start"

_BATCHED_CALL_ID = re.compile(r"^\d+_(.+)$")


def is_tool_start(item: object) -> bool:
    return isinstance(item, Mapping) and item.get("kind") == TOOL_START


def tool_start_batch(call_id: str) -> str:
    """The batch a provisional call belongs to; an unbatched id is its own batch."""

    match = _BATCHED_CALL_ID.match(call_id)
    return match.group(1) if match else call_id


def later_batch_closes(open_call_id: str, new_call_id: str) -> bool:
    """Whether a call starting in a later Cursor batch means the open one has returned.

    Only batched ids (`<n>_tool_<batch>`) say which batch a call is in; any
    other id never closes or is closed this way.
    """

    if not _BATCHED_CALL_ID.match(open_call_id) or not _BATCHED_CALL_ID.match(new_call_id):
        return False
    return tool_start_batch(open_call_id) != tool_start_batch(new_call_id)


def superseded_tool_start_ids(events: Iterable[Mapping[str, object]]) -> set[str]:
    """Event ids of provisional call rows whose complete call row is present.

    Each event is a served wire row (`event_id`, `role`, `tool_name`,
    `tool_call_id`, `item`).
    """

    starts: dict[str, list[str]] = {}
    complete: set[str] = set()
    for event in events:
        call_id = event.get("tool_call_id")
        if not call_id or not event.get("tool_name") or event.get("role") != "assistant":
            continue
        if is_tool_start(event.get("item")):
            starts.setdefault(str(call_id), []).append(str(event.get("event_id")))
        else:
            complete.add(str(call_id))
    return {event_id for call_id, ids in starts.items() if call_id in complete for event_id in ids}


def running_tool_start_call_ids(events: list[Mapping[str, object]]) -> set[str]:
    """Call ids of the provisional rows that may still be running.

    Only the newest batch of starts can be running, and only while nothing but
    starts has followed it; anything the turn writes after (its final message,
    a result, a user turn) means the starts before it are finished or replaced.
    """

    last_start = None
    for index in range(len(events) - 1, -1, -1):
        event = events[index]
        if is_tool_start(event.get("item")):
            last_start = index
            break
        if event.get("role") in {"assistant", "tool", "user"}:
            return set()
    if last_start is None:
        return set()
    batch = tool_start_batch(str(events[last_start].get("tool_call_id") or ""))
    running: set[str] = set()
    for event in events[: last_start + 1]:
        call_id = event.get("tool_call_id")
        if call_id and is_tool_start(event.get("item")) and tool_start_batch(str(call_id)) == batch:
            running.add(str(call_id))
    return running
