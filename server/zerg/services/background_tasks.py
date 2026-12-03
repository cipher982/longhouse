"""Background tasks a session started, joined from its transcript facts.

Antigravity returns a handle (``<conversation>/task-N``) for work it runs in
the background: the parser records a ``delegation.background`` fact when a
task starts and a ``delegation.task_notification`` fact when it finishes, is
cancelled or fires, plus a ``*`` notice when the runtime drops every task at
once. The transcript read uses this to settle the call that started each
task; the session state uses it to list the tasks still running.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from dataclasses import field
from typing import Any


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


@dataclass
class BackgroundTasks:
    """The session's background tasks, joined by task id.

    A provider that returns a handle for background work (Antigravity
    ``task-N``) records a ``delegation.background`` fact naming the call that
    started the task, and a ``delegation.task_notification`` fact when it
    finishes, is cancelled or fires. The join is by task id, so it does not
    depend on where either row falls in a page. Claude's
    ``delegation.background`` (a pending-agent count, no task id) is not a task.
    """

    started: dict[str, dict[str, Any]] = field(default_factory=dict)
    terminal: dict[str, str] = field(default_factory=dict)
    # Where each task started and where the runtime dropped every task at once
    # (Antigravity's server-restart notice, task id ``*``), as (at, position).
    started_at: dict[str, tuple[str, int]] = field(default_factory=dict)
    all_stopped_at: list[tuple[str, int]] = field(default_factory=list)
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

    def open_tasks(self) -> list[tuple[str, dict[str, Any], str]]:
        """Tasks with a start and no end, oldest first: (task id, start payload, started at).

        A task the runtime dropped with every other one (a later ``*`` notice)
        is not open, though no notice of its own ever arrives.
        """
        open_ids = []
        for task_id, started_at in self.started_at.items():
            if task_id in self.terminal or any(stop > started_at for stop in self.all_stopped_at):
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


def fact_order(fact: Mapping[str, object]) -> tuple[str, int]:
    position = fact.get("source_position")
    return (str(fact.get("at") or ""), position if type(position) is int else 0)
