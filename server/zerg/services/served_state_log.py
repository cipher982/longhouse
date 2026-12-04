"""A log line each time the state a surface is served for a session changes.

Served session state is projected on read, and the facts it came from keep only
their newest head per run and source. Without this there is no way to answer
"what did the phone show at 00:43": the row was gone the moment the next fact
arrived. One line per change of what a reader would see (headline key and
label, signal, run), not per read, so a list polled every few seconds logs
nothing while nothing changes.

The memory is per process and bounded; a restart or eviction logs the next read
of a session once, which is the honest thing to do.
"""

from __future__ import annotations

import logging
import threading
from collections import OrderedDict
from typing import Any

logger = logging.getLogger(__name__)

_MAX_SESSIONS = 4096
_lock = threading.Lock()
_last: OrderedDict[tuple[str, str], tuple[Any, ...]] = OrderedDict()


def _iso(value: Any) -> str | None:
    if value is None:
        return None
    isoformat = getattr(value, "isoformat", None)
    return isoformat() if callable(isoformat) else str(value)


def record_served_state(response: Any, *, surface: str) -> None:
    """Log `response`'s served state for `surface` when it differs from the last one served."""

    state = getattr(response, "session_state", None)
    if state is None:
        return
    presentation = state.presentation
    primary = presentation.primary
    activity = state.activity
    run = state.run
    delegation = getattr(state, "delegation", None)
    delegation_count = getattr(delegation, "count", None) if delegation is not None else None
    anchor_iso = _iso(getattr(response, "timeline_anchor_at", None))
    signature = (
        primary.key if primary else None,
        primary.label if primary else None,
        primary.tone if primary else None,
        presentation.signal.state if presentation.signal else None,
        run.id if run else None,
        run.lifecycle if run else None,
        delegation_count,
        # Track anchor changes while idle/non-working so an age jump ("Idle · 2m ago" -> "Idle · 6h ago")
        # on the same run still emits a transition without spamming every active phase tick.
        anchor_iso if (primary is None or primary.key not in {"thinking", "executing"}) else None,
    )
    key = (str(response.id), surface)
    with _lock:
        if _last.get(key) == signature:
            _last.move_to_end(key)
            return
        previous = _last.get(key)
        _last[key] = signature
        _last.move_to_end(key)
        while len(_last) > _MAX_SESSIONS:
            _last.popitem(last=False)
    logger.info(
        "served_state_transition session=%s surface=%s primary=%s label=%r tone=%s signal=%s "
        "activity=%s/%s source=%s observed_at=%s delegation_count=%s run=%s/%s anchor=%s last_activity_at=%s commit_seq=%s was=%s",
        response.id,
        surface,
        signature[0],
        signature[1],
        signature[2],
        signature[3],
        activity.state,
        activity.raw_kind,
        activity.source,
        _iso(activity.observed_at),
        delegation_count,
        signature[4],
        signature[5],
        anchor_iso,
        _iso(getattr(response, "last_activity_at", None)),
        state.commit_seq,
        None if previous is None else f"{previous[0]}:{previous[1]!r}",
    )
