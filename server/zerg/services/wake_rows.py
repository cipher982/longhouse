"""The transcript rows an ingest commit added, sent with the wake that announces it.

A browser viewing a session used to learn of new rows from a wake and then wait
for them: each stream connection rebuilt a 40-row workspace after a catalog
lookup (p50 about 480 ms, p95 2.2 s on dogfood), or read them over HTTP. The
ingest path already holds the rows it just committed, so it projects them once,
here, and the wake carries them to every viewer.

Pushed rows must be exactly what a read at the commit's transcript revision
returns, so they are projected by the read's own code (``_page_items`` and
``lite_projection``) and sent only when nothing a read would add can be missing:

- the catalog says the commit only appended rows to the generation already
  served (``render_append`` from ``storage.raw_object.commit.v2``), so the
  revision before it is the one these rows follow;
- every input the read would use for these rows is in the commit itself: its
  render records and the provider facts it stored (with the turn-end seals the
  catalog derived). Rows whose read also needs session-wide state (a user row's
  send receipt and head-branch siblings, a provider notification's task facts,
  a background call, an image, an API error notice) are not sent;
- a held row a read would now show differently is named: a call this commit
  finished gets its new state in ``tool_states``. Rows the client holds that
  only a read can redo (a provisional tool start, a notice after the last row,
  a turn end that may move) are the client's to check; it reads instead.

Anything else sends no rows and says why (``rows_skipped``), and the client
reads as before. The client applies rows only when they move it from the
revision it holds (``base_revision``) to the next one (``transcript_revision``).
"""

from __future__ import annotations

import json
import logging
import threading
from collections import OrderedDict
from collections.abc import Callable
from collections.abc import Mapping
from types import SimpleNamespace
from typing import Any
from uuid import UUID

from zerg.services.background_tasks import TURN_PENDING_BACKGROUND
from zerg.services.session_provider_facts import provider_facts_from_rows
from zerg.services.tool_presentation import manage_task_call
from zerg.services.transcript_lite import lite_projection
from zerg.storage_v2.row_identity import served_event_id

logger = logging.getLogger(__name__)

# Facts the read joins onto rows that a commit's own facts fully decide.
ROW_FACT_KINDS = frozenset(
    {"tool.intent", "message.phase", "step.thinking", "context.compaction", "turn.duration", "turn.end", TURN_PENDING_BACKGROUND}
)
# Facts the read joins with session-wide state (an error notice placed by time,
# task summaries and states, queued copies, which notices a parent owns): a
# commit that stores one is read instead. Other kinds decorate no row.
_READ_ONLY_FACT_KINDS = frozenset(
    {"step.api_error", "delegation.task_notification", "delegation.waiting", "delegation.background", "delegation.spawn"}
)
_TURN_KINDS = frozenset({"turn.duration", "turn.end"})
# Rows a wake carries at most, as encoded JSON. One live envelope is a few KB;
# lite rows bound tool bodies, so this is reached only by a burst of catch-up.
WAKE_ROWS_MAX_BYTES = 128_000


def _skip(reason: str) -> tuple[None, str]:
    return None, reason


def _turn_end_stays_in(events: list[dict[str, Any]], facts: list[dict[str, Any]]) -> bool:
    """Whether every turn end in these facts anchors to one of these rows, or to none.

    ``turn_ends_by_event`` walks back from the fact's time to the newest
    non-system row, stopping at a user row. Rows the reader already holds are
    older than every row here, so the walk ends the same way on a read unless
    it runs off the start of these rows.
    """

    from zerg.services.session_provider_facts import _event_time

    timed = sorted(
        ((at, event.get("role")) for event in events if (at := _event_time(event)) is not None),
        key=lambda item: item[0],
    )
    for fact in facts:
        if fact.get("kind") not in _TURN_KINDS:
            continue
        # A user row ends the walk with no anchor, any other non-system row is the anchor.
        if not any(role != "system" for at, role in timed if at <= fact["at"]):
            return False
    return True


def _intent_calls(fact: Mapping[str, Any]) -> set[str]:
    raw_payload = fact.get("payload")
    payload: Mapping[str, Any] = raw_payload if isinstance(raw_payload, Mapping) else {}
    named = {str(payload["tool_call_id"])} if payload.get("tool_call_id") else set()
    for item in payload.get("items") or []:
        if isinstance(item, Mapping) and item.get("tool_call_id"):
            named.add(str(item["tool_call_id"]))
    return named


def build_wake_rows(
    *,
    session_id: UUID,
    owner_id: int | None,
    provider: str,
    lane: str,
    commit: Mapping[str, Any],
    load_events: Callable[[], list[dict[str, Any]] | None],
    records: list[Any],
    media_refs: list[Any] | None,
) -> tuple[dict[str, Any] | None, str]:
    """The lite rows this commit added, or None and why not.

    ``load_events`` returns the commit's render records as the read's wire rows, in the
    read's order and after its own filters (None when one could not be
    served); ``records`` are the render records themselves.
    """

    from zerg.services.storage_v2_workspace import _page_items
    from zerg.services.storage_v2_workspace import _projection

    if lane != "live":
        return _skip("backfill")
    append = commit.get("render_append")
    if not isinstance(append, Mapping):
        return _skip(str(append or "no_render"))
    if owner_id is None:
        return _skip("no_owner")
    if media_refs:
        return _skip("media")
    for record in records:
        role = getattr(record, "role", None)
        if role == "user":
            # Its send receipt (input origin) and, for Claude, whether it
            # replaces an earlier prompt (a rewind) are session-wide.
            return _skip("user_row")
        if getattr(record, "branch_kind", None) == "abandoned":
            return _skip("abandoned_row")
        if getattr(record, "interaction_kind", None) == "provider_notification":
            return _skip("notification")
        item = getattr(record, "item", None)
        if isinstance(item, Mapping) and item.get("outcome") == "background":
            return _skip("background_tool")
        if manage_task_call(getattr(record, "tool_name", None), getattr(record, "tool_input_json", None)) is not None:
            return _skip("task_tool")

    # Decoding the sealed representation can cost a full JSON round trip.
    # Do it only once we know these records are eligible for push.
    events = load_events()
    if events is None:
        return _skip("unservable_row")
    served_ids = [served_event_id(event) for event in events]
    if len(set(served_ids)) != len(served_ids):
        # A read serves a record held twice at one time once and names a later
        # repeat by its place (``ReadCopies``, ``name_repeats``).
        return _skip("repeated_row_id")

    stored = provider_facts_from_rows(list(append.get("facts") or []))
    call_ids = {str(event["tool_call_id"]) for event in events if event.get("tool_call_id")}
    facts: list[dict[str, Any]] = []
    for fact in stored:
        kind = str(fact.get("kind") or "")
        if kind in _READ_ONLY_FACT_KINDS:
            return _skip(f"fact:{kind}")
        if kind == "tool.intent" and not _intent_calls(fact) <= call_ids:
            # An intent also names a parent's call to the notices a read
            # filters; one for a call outside this commit may show a held one.
            return _skip("fact:tool.intent")
        if kind in ROW_FACT_KINDS:
            facts.append(fact)
    facts.sort(key=lambda fact: (fact["at"], int(fact.get("source_position") or 0)), reverse=True)

    if not _turn_end_stays_in(events, facts):
        return _skip("turn_end_anchor")

    session = SimpleNamespace(provider=provider, runtime_display=None, session_state=None)
    generation_id = str(append["generation_id"])
    page = {"events": events, "total": len(events), "has_more": False, "next_cursor": None, "generation_id": generation_id}
    items, _turn_ends = _page_items(
        owner_id=owner_id,
        session_id=session_id,
        session=session,
        anchor="tail",
        cursor=None,
        page=page,
        receipts=[],
        facts=facts,
        media_refs=[],
        machine_sleeps=[],
    )
    served = [item.get("event") for item in items]
    if len(items) != len(events) or any(not isinstance(event, Mapping) or not event.get("cursor") for event in served):
        return _skip("notice")
    for event in served:
        compaction = event.get("compaction") if isinstance(event, Mapping) else None
        if isinstance(compaction, Mapping) and compaction.get("legacy"):
            return _skip("legacy_compaction")

    # A held call this commit finished reads as finished now.
    tool_states: dict[str, str] = {}
    for event in events:
        call_id = event.get("tool_call_id")
        if event.get("role") != "tool" or not call_id:
            continue
        item = event.get("item")
        tool_states[str(call_id)] = "failed" if isinstance(item, Mapping) and item.get("outcome") == "failed" else "completed"

    revision = int(commit["transcript_revision"])
    projection = _projection(
        session_id=session_id,
        session=session,
        branch_mode="head",
        anchor="tail",
        cursor=None,
        page={**page, "total": 0, "abandoned_events": 0},
        items=items,
        transcript_revision_override=revision,
    )
    lite = lite_projection(projection)
    rows = {
        "base_revision": int(append["previous_transcript_revision"]),
        "transcript_revision": revision,
        "generation_id": generation_id,
        "root_session_id": lite["root_session_id"],
        "focus_session_id": lite["focus_session_id"],
        "head_session_id": lite["head_session_id"],
        "path_session_ids": lite["path_session_ids"],
        "branch_mode": "head",
        "detail": lite["detail"],
        "items": lite["items"],
        "tool_presentations": lite["tool_presentations"],
        "tool_states": tool_states,
        "events_added": int(append.get("events_added") or 0),
    }
    return rows, ""


class WakeRowsStore:
    """Encoded rows by wake, for the stream to splice into each viewer's frame.

    Kept beside the pubsub topic, not in it: a topic buffers a thousand wakes
    for reconnect replay, and rows are only worth sending to a viewer as the
    wake happens. A frame written after its rows aged out simply has none, and
    that client reads.
    """

    def __init__(self, capacity: int = 256) -> None:
        self._capacity = capacity
        self._rows: OrderedDict[str, str] = OrderedDict()
        self._lock = threading.Lock()
        self._next = 0

    def put(self, rows: Mapping[str, Any]) -> str | None:
        encoded = json.dumps(rows, separators=(",", ":"), default=str)
        if len(encoded) > WAKE_ROWS_MAX_BYTES:
            return None
        with self._lock:
            self._next += 1
            token = f"r{self._next}"
            self._rows[token] = encoded
            while len(self._rows) > self._capacity:
                self._rows.popitem(last=False)
        return token

    def get(self, token: object) -> str | None:
        if not isinstance(token, str):
            return None
        with self._lock:
            return self._rows.get(token)

    def clear(self) -> None:
        with self._lock:
            self._rows.clear()


_store = WakeRowsStore()


def wake_rows_store() -> WakeRowsStore:
    return _store


def encode_wake_rows(session_id: str, rows: dict[str, Any] | None, skipped: str) -> dict[str, Any]:
    """The wake payload fields for these rows: a store token, or why there are none."""

    if rows is None:
        return {"rows_skipped": skipped} if skipped else {}
    token = _store.put(rows)
    if token is None:
        return {"rows_skipped": "too_large"}
    return {"rows_token": token}


__all__ = [
    "ROW_FACT_KINDS",
    "WAKE_ROWS_MAX_BYTES",
    "WakeRowsStore",
    "build_wake_rows",
    "encode_wake_rows",
    "wake_rows_store",
]
