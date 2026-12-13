"""Background tasks a session started, joined from its transcript facts.

A provider that returns a handle for work it runs in the background
(Antigravity ``<conversation>/task-N``, Claude's ``backgroundTaskId`` for a
Bash command and ``agentId`` for an async Agent) gets a ``delegation.background``
fact when the task starts and a ``delegation.task_notification`` fact when it
finishes, is stopped or fires, plus a ``*`` notice when the runtime drops every
task at once. The transcript read uses this to settle the call that started
each task; the session state uses it to list the tasks still running; catalogd
seals what each turn end left running from it.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from dataclasses import field
from datetime import UTC
from datetime import datetime
from typing import Any

# How many of the newest task starts and task notices a session read carries.
# A task outside the notice window may have ended without the read seeing it.
TASK_START_READ_LIMIT = 32
TASK_NOTICE_READ_LIMIT = 64


def task_notification_entries(payload: object) -> list[dict[str, Any]]:
    if not isinstance(payload, Mapping):
        return []
    entries = [dict(payload)]
    extra = payload.get("additional_items")
    if isinstance(extra, list):
        source = payload.get("source")
        for item in extra:
            if isinstance(item, Mapping):
                entry = dict(item)
                if source and "source" not in entry:
                    entry["source"] = source
                entries.append(entry)
    return entries


# A background task's terminal status, as the state of the call that started it.
TASK_STATUS_CALL_STATE = {
    "completed": "completed",
    "fired": "completed",
    "failed": "failed",
    "timed_out": "failed",
    "cancelled": "dropped",
    "canceled": "dropped",
    "killed": "dropped",
    "stopped": "dropped",
    "aborted": "dropped",
}
TASK_NOTICE_FILL_KEYS = ("tool_use_id", "summary", "tool_name")

# What each tool runs when it backgrounds work, as a delegation kind
# (Antigravity's tools, then Claude's). Anything else is a plain task, which
# never makes an idle session read as working. The engine's ACP monitor names
# live work the same way (`background_call_kind` in engine/src/antigravity_acp.rs).
TASK_KINDS = {
    "run_command": "shell",
    "invoke_subagent": "subagent",
    "invoke-subagent": "subagent",
    "swarm": "subagent",
    "schedule": "timer",
    "bash": "shell",
    "agent": "subagent",
}


def task_kind(start: Mapping[str, Any]) -> str:
    return TASK_KINDS.get(str(start.get("tool_name") or "").lower(), "other")


def is_timer(start: Mapping[str, Any]) -> bool:
    """A ``schedule`` timer is waiting, not working; the session's schedules list it."""
    return str(start.get("tool_name") or "").lower() == "schedule"


def is_child_session(start: Mapping[str, Any]) -> bool:
    """A Claude async Agent runs as a child session with its own transcript and live head."""
    return str(start.get("tool_name") or "") == "Agent"


@dataclass
class BackgroundTasks:
    """The session's background tasks, joined by task id.

    A provider that returns a handle for background work (Antigravity
    ``task-N``) records a ``delegation.background`` fact naming the call that
    started the task, and a ``delegation.task_notification`` fact when it
    finishes, is cancelled or fires. The join is by task id, so it does not
    depend on where either row falls in a page. The ``delegation.background``
    Claude writes at a turn end (a pending-agent count, no task id) is not a task.
    """

    started: dict[str, dict[str, Any]] = field(default_factory=dict)
    terminal: dict[str, str] = field(default_factory=dict)
    # Where each task started and where the runtime dropped every task at once
    # (Antigravity's server-restart notice, task id ``*``), as (at, position).
    started_at: dict[str, tuple[datetime, int]] = field(default_factory=dict)
    all_stopped_at: list[tuple[datetime, int]] = field(default_factory=list)
    # The oldest notice seen, and how many: a full window may have dropped the
    # end of a task that started before it.
    oldest_notice_at: tuple[datetime, int] | None = None
    notice_count: int = 0
    task_by_call: dict[str, str] = field(default_factory=dict)
    # What each started task does, in the words of the call that started it.
    summaries: dict[str, str] = field(default_factory=dict)

    @classmethod
    def from_facts(cls, facts: list[dict[str, object]]) -> BackgroundTasks:
        tasks = cls()
        # Facts arrive newest first, so the first status seen for a task is its latest.
        for fact in facts:
            kind = fact.get("kind")
            payload = fact.get("payload")
            if kind == "delegation.background" and isinstance(payload, Mapping):
                task_id = str(payload.get("task_id") or "").strip()
                if not task_id:
                    continue
                tasks.started.setdefault(task_id, dict(payload))
                tasks.started_at.setdefault(task_id, fact_order(fact))
                summary = payload.get("summary")
                if isinstance(summary, str) and summary.strip():
                    tasks.summaries.setdefault(task_id, summary)
                call_id = str(payload.get("tool_use_id") or "").strip()
                if call_id:
                    tasks.task_by_call.setdefault(call_id, task_id)
            elif kind == "delegation.task_notification":
                tasks.notice_count += 1
                tasks.oldest_notice_at = fact_order(fact)
                for entry in task_notification_entries(payload):
                    task_id = str(entry.get("task_id") or "").strip()
                    status = str(entry.get("status") or "").strip().lower()
                    if task_id == "*" and status in TASK_STATUS_CALL_STATE:
                        tasks.all_stopped_at.append(fact_order(fact))
                    elif task_id and status in TASK_STATUS_CALL_STATE:
                        tasks.terminal.setdefault(task_id, status)
        return tasks

    def call_state(self, tool_call_id: str | None, *, closed: bool) -> str:
        """The state of a call whose result was a background handle.

        Running only while the task has a start and no end and the session is
        open; a cancelled task's call is dropped. Anything else, including old
        history recorded before these facts existed, reads as completed.
        """
        task_id = self.task_by_call.get(tool_call_id or "")
        if task_id is None:
            return "completed"
        status = self.terminal.get(task_id)
        if status is None:
            started_at = self.started_at.get(task_id)
            if started_at is not None and any(stop > started_at for stop in self.all_stopped_at):
                return "dropped"
            return "completed" if closed else "running"
        return TASK_STATUS_CALL_STATE.get(status, "completed")

    def open_tasks(self) -> list[tuple[str, dict[str, Any], datetime]]:
        """Tasks with a start and no end, oldest first: (task id, start payload, started at).

        A task the runtime dropped with every other one (a later ``*`` notice)
        is not open, though no notice of its own ever arrives. Nor is one that
        started before the oldest notice of a full window: its end may be in
        the notices the read left out.
        """
        horizon = self.oldest_notice_at if self.notice_count >= TASK_NOTICE_READ_LIMIT else None
        open_ids = []
        for task_id, started_at in self.started_at.items():
            if task_id in self.terminal or any(stop > started_at for stop in self.all_stopped_at):
                continue
            if horizon is not None and started_at < horizon:
                continue
            open_ids.append((started_at, task_id))
        return [(task_id, self.started[task_id], started_at[0]) for started_at, task_id in sorted(open_ids)]

    def enrich(self, notification: dict[str, Any], content_text: object = None) -> dict[str, Any]:
        """Fill a notice's missing call id, summary and tool name from the call that started its task.

        An Antigravity notice's fact carries no output, which would put every
        task's output into each session read; the notice row's own text holds
        it, below its first line ("Task id ... finished with result:").
        """
        if notification.get("source") == "antigravity_task_notice" and not notification.get("result") and isinstance(content_text, str):
            first, _, rest = content_text.partition("\n")
            if first.startswith("Task id ") and rest.strip():
                notification["result"] = rest.strip()
        started = self.started.get(str(notification.get("task_id") or "").strip())
        if started is None:
            return notification
        for key in TASK_NOTICE_FILL_KEYS:
            if not notification.get(key) and started.get(key):
                notification[key] = started[key]
        return notification


def fact_order(fact: Mapping[str, object]) -> tuple[datetime, int]:
    position = fact.get("source_position")
    return (_fact_at(fact.get("at")), position if type(position) is int else 0)


def _fact_at(value: object) -> datetime:
    """A fact's time as an aware datetime, so ``Z`` and ``+00:00`` strings compare correctly."""
    if isinstance(value, str):
        try:
            value = datetime.fromisoformat(value.strip().replace("Z", "+00:00"))
        except ValueError:
            value = None
    if not isinstance(value, datetime):
        return datetime.min.replace(tzinfo=UTC)
    return value if value.tzinfo is not None else value.replace(tzinfo=UTC)


# The derived fact a turn end's background work is sealed into, at the turn
# end's own position. Catalogd writes one for every turn end, once, when the
# turn end is stored: the count by kind, and the open tasks themselves so the
# next turn end folds on from it instead of from the start of the transcript.
TURN_PENDING_BACKGROUND = "turn.pending_background"
TASK_FACT_KINDS = ("delegation.background", "delegation.task_notification")
# A runtime that never reports some task ends (a process killed hard) must not
# grow a seal without bound; the newest starts are kept.
SEALED_OPEN_TASK_LIMIT = 256


def pending_at_turn_ends(
    task_facts: list[tuple[int, str, Mapping[str, Any]]],
    turn_end_positions: list[int],
    *,
    open_before: Mapping[str, str] | None = None,
) -> dict[int, dict[str, str]]:
    """The background tasks still running at each turn end: task id to kind.

    ``task_facts`` are (position, kind, payload) for one source, in any order:
    task starts and task notices after the point ``open_before`` describes
    (the tasks open there; empty for the start of the source). A task runs at
    a turn end when it started before it and neither its own end nor a stop of
    every task came before it. Timers count: a timer is set to wake the loop,
    so a loop that stopped with one set did not stop for good. The walk is one
    pass in source order, so the answer depends only on what the transcript
    says before each end. Every end gets an entry, empty when nothing ran.
    """
    open_tasks: dict[str, str] = dict(open_before or {})
    ends = sorted(set(turn_end_positions))
    result: dict[int, dict[str, str]] = {}
    settled = set()
    next_end = 0
    for position, kind, payload in sorted(task_facts, key=lambda fact: fact[0]):
        while next_end < len(ends) and ends[next_end] <= position:
            result[ends[next_end]] = _newest(open_tasks)
            next_end += 1
        if kind == "delegation.background":
            task_id = str(payload.get("task_id") or "").strip()
            if task_id and (task_id, str(payload.get("tool_use_id") or "")) not in settled:
                open_tasks.pop(task_id, None)
                open_tasks[task_id] = task_kind(payload)
        elif kind == "delegation.task_notification":
            for entry in task_notification_entries(payload):
                task_id = str(entry.get("task_id") or "").strip()
                if str(entry.get("status") or "").strip().lower() not in TASK_STATUS_CALL_STATE:
                    continue
                if task_id == "*":
                    open_tasks.clear()
                else:
                    settled.add((task_id, str(entry.get("tool_use_id") or "")))
                    open_tasks.pop(task_id, None)
    for position in ends[next_end:]:
        result[position] = _newest(open_tasks)
    return result


def count_by_kind(open_tasks: Mapping[str, str]) -> dict[str, int]:
    kinds: dict[str, int] = {}
    for kind in open_tasks.values():
        kinds[kind] = kinds.get(kind, 0) + 1
    return kinds


def _newest(open_tasks: Mapping[str, str]) -> dict[str, str]:
    """The open tasks, oldest start first, capped at the newest ``SEALED_OPEN_TASK_LIMIT``."""
    return dict(list(open_tasks.items())[-SEALED_OPEN_TASK_LIMIT:])
