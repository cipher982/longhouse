"""Project provider-authored facts onto the session surfaces clients render.

A provider writes turn durations, recaps and titles into its own transcript on
lines the render surface never shows. The engine parses them into typed facts
and ships them beside the raw bytes; catalogd keeps one row per source line.
This module turns those rows into the decorations the API serves: the
`turn_end` footer on the event a turn finished on, and the session's
`last_turn`.
"""

from __future__ import annotations

import json
import logging
import math
from collections.abc import Mapping
from datetime import UTC
from datetime import datetime
from typing import Any
from uuid import UUID

from zerg.catalogd.client import CatalogClient
from zerg.services.background_tasks import TASK_STATUS_CALL_STATE
from zerg.services.background_tasks import TURN_PENDING_BACKGROUND
from zerg.services.background_tasks import count_by_kind
from zerg.services.background_tasks import task_notification_entries
from zerg.services.delegation_words import counted_kinds
from zerg.services.model_identity import parse_model_ref
from zerg.services.model_identity import short_model_name as _canonical_short_model_name
from zerg.services.model_identity import visible_route_for_harness
from zerg.storage_v2.row_identity import served_event_id

logger = logging.getLogger(__name__)

_LIST_TIMEOUT_SECONDS = 4.25
TURN_DURATION = "turn.duration"
TURN_END = "turn.end"
SESSION_RECAP = "session.recap"
SESSION_GOAL = "session.goal"
SESSION_TITLE = "session.title"
STEP_USAGE = "step.usage"
SESSION_COST = "session.cost"
SESSION_PERMISSION_MODE = "session.permission_mode"
SESSION_WORKTREE = "session.worktree"
DELEGATION_WAITING = "delegation.waiting"
DELEGATION_SCHEDULED = "delegation.scheduled"
SESSION_CHECKLIST = "session.checklist"

_CHECKLIST_TERMINAL_STATUSES = frozenset({"completed", "skipped", "failed"})
_CHECKLIST_LIVE_ACTIVITY_STATES = frozenset({"thinking", "executing", "waiting_approval", "waiting_user"})


def _as_float(value: object) -> float | None:
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        numeric = float(value)
        return numeric if math.isfinite(numeric) else None
    if isinstance(value, str):
        raw = value.strip()
        if not raw:
            return None
        try:
            numeric = float(raw)
        except ValueError:
            return None
        return numeric if math.isfinite(numeric) else None
    return None


def _parse_at(value: object) -> datetime | None:
    if isinstance(value, datetime):
        return value if value.tzinfo is not None else value.replace(tzinfo=UTC)
    if not isinstance(value, str) or not value:
        return None
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None
    return parsed if parsed.tzinfo is not None else parsed.replace(tzinfo=UTC)


async def session_provider_facts(catalogd: CatalogClient, session_id: UUID | str) -> list[dict[str, Any]]:
    """Recent provider facts for a session, newest first, payload decoded."""
    try:
        result = await catalogd.call(
            "session.provider_facts.list.v2",
            {"session_id": str(session_id)},
            timeout_seconds=_LIST_TIMEOUT_SECONDS,
        )
    except Exception:  # noqa: BLE001 - a page without provider facts still renders
        logger.warning("Failed to list provider facts for session %s", session_id, exc_info=True)
        return []
    return provider_facts_from_rows(result.get("facts") if isinstance(result, dict) else None)


def provider_facts_from_rows(facts: object) -> list[dict[str, Any]]:
    """Catalog fact rows (from the list RPC or the session read) as the API projects them."""
    if not isinstance(facts, list):
        return []
    projected: list[dict[str, Any]] = []
    for fact in facts:
        if not isinstance(fact, dict):
            continue
        payload = fact.get("payload")
        if isinstance(payload, str):
            try:
                payload = json.loads(payload)
            except ValueError:
                payload = {}
        at = _parse_at(fact.get("at"))
        if at is None or not isinstance(payload, dict):
            continue
        projected.append(
            {
                "kind": str(fact.get("kind") or ""),
                "at": at,
                "source_position": fact.get("source_position"),
                # "hook" marks a failure the provider reported outside its transcript.
                "source_epoch": fact.get("source_epoch"),
                "payload": payload,
            }
        )
    return projected


def _event_time(event: dict[str, object]) -> datetime | None:
    return _parse_at(event.get("timestamp"))


def turn_ends_by_event(
    facts: list[dict[str, Any]],
    events: list[dict[str, object]],
    *,
    page_is_tail: bool = True,
) -> dict[str, dict[str, Any]]:
    """Anchor each turn-ending fact (`turn.duration` / `turn.end`) to its turn's final reply.

    A turn is the run of non-user events after the last user event before the
    fact; the anchor is the newest of those at or before the fact's time. Turn
    ends are keyed by the id the row is served under (``served_id``), since two
    sources of one session can share an engine id.
    Claude writes `turn_duration` and `stop_hook_summary` (`turn.end`) after
    the turn's final assistant message and Codex's `task_complete` behaves the
    same, so the rule is provider-neutral.

    A turn end is where the main loop stopped, not proof that the session is
    done: background work it started can still be running and wake it again.
    The end says what was still running at that point of the transcript, as
    catalogd sealed it beside the turn end when it was written
    (`turn.pending_background`, from the transcript's own task starts and
    ends), with the provider's own agent count in place of the sealed one when
    it writes one (Claude's `pendingBackgroundAgentCount`). It records that
    moment and is never restated from live state.
    """
    sealed = _sealed_pending_by_position(facts)
    ordered = sorted(
        (
            (time, served_event_id(event), event.get("role"))
            for event in events
            if (time := _event_time(event)) is not None and event.get("event_id")
        ),
        key=lambda item: item[0],
    )
    decorations: dict[str, dict[str, Any]] = {}
    relevant = sorted(
        (f for f in facts if f.get("kind") in {TURN_DURATION, TURN_END}),
        key=lambda f: (f["at"], 0 if f.get("kind") == TURN_DURATION else 1, int(f.get("source_position") or 0)),
    )
    for fact in relevant:
        before = [item for item in ordered if item[0] <= fact["at"]]
        if not before or (len(before) == len(ordered) and not page_is_tail):
            continue
        anchor = None
        for _time, event_id, role in reversed(before):
            if role == "user":
                break
            if role != "system":
                anchor = event_id
                break
        if anchor is None:
            continue
        payload = fact["payload"]
        kind = fact.get("kind")
        if kind == TURN_DURATION:
            duration_ms = payload.get("duration_ms")
            if not isinstance(duration_ms, int):
                continue
            message_count = payload.get("message_count")
            pending_bg = payload.get("pending_background_agents")
            existing = decorations.get(anchor) or {}
            resolved_pending_bg = pending_bg if type(pending_bg) is int and pending_bg > 0 else existing.get("pending_background_agents")
            decorations[anchor] = {
                "duration_ms": duration_ms,
                "ended_at": fact["at"].isoformat(),
                "message_count": message_count if isinstance(message_count, int) else existing.get("message_count"),
                "outcome": existing["outcome"]
                if existing.get("outcome") in {"aborted", "interrupted", "error"}
                else _turn_outcome(payload),
                **({"pending_background_agents": resolved_pending_bg} if resolved_pending_bg is not None else {}),
                **({"stop_hook_continued": existing["stop_hook_continued"]} if "stop_hook_continued" in existing else {}),
                **({"stop_hook_summary": existing["stop_hook_summary"]} if "stop_hook_summary" in existing else {}),
                **({"source": existing["source"]} if "source" in existing else {}),
            }
            _set_pending(decorations[anchor], sealed.get(_fact_position(fact)), existing)
        else:
            existing = dict(decorations.get(anchor) or {})
            duration_val = payload.get("duration_ms") if isinstance(payload.get("duration_ms"), int) else existing.get("duration_ms", 0)
            msg_count = payload.get("message_count") if isinstance(payload.get("message_count"), int) else existing.get("message_count")
            entry: dict[str, Any] = {
                "duration_ms": int(duration_val),
                "ended_at": existing.get("ended_at") or fact["at"].isoformat(),
                "message_count": msg_count,
                "outcome": _turn_outcome(payload),
            }
            if isinstance(payload.get("stop_hook_continued"), bool):
                entry["stop_hook_continued"] = payload["stop_hook_continued"]
            elif "stop_hook_continued" in existing:
                entry["stop_hook_continued"] = existing["stop_hook_continued"]
            if type(existing.get("pending_background_agents")) is int and existing["pending_background_agents"] > 0:
                entry["pending_background_agents"] = existing["pending_background_agents"]
            summary = payload.get("stop_hook_summary")
            if isinstance(summary, str) and summary.strip():
                entry["stop_hook_summary"] = summary.strip()
            elif "stop_hook_summary" in existing:
                entry["stop_hook_summary"] = existing["stop_hook_summary"]
            source = payload.get("source")
            if isinstance(source, str) and source.strip():
                entry["source"] = source.strip()
            elif "source" in existing:
                entry["source"] = existing["source"]
            _set_pending(entry, sealed.get(_fact_position(fact)), existing)
            decorations[anchor] = entry
    return decorations


def _fact_position(fact: Mapping[str, Any]) -> tuple[object, object]:
    return (fact.get("source_epoch"), fact.get("source_position"))


_Seal = tuple[dict[str, int], list[str]]


def _sealed_pending_by_position(facts: list[dict[str, Any]]) -> dict[tuple[object, object], _Seal]:
    """Correct old seals with early notices. Later notices only annotate history."""
    notices = {}
    for fact in facts:
        if fact.get("kind") != "delegation.task_notification":
            continue
        epoch, position = _fact_position(fact)
        if not isinstance(position, int):
            continue
        payload = fact["payload"]
        for notice in task_notification_entries(payload):
            status = str(notice.get("status") or "").lower()
            if status in TASK_STATUS_CALL_STATE:
                identity = (epoch, str(notice.get("task_id")), str(notice.get("tool_use_id") or ""))
                if identity not in notices or position < notices[identity][0]:
                    notices[identity] = (position, notice, status)

    sealed = {}
    starts = {}
    timeline = (f for f in facts if f.get("kind") in {TURN_PENDING_BACKGROUND, "delegation.background"})
    for fact in sorted(timeline, key=lambda f: int(f.get("source_position") or 0)):
        key = _fact_position(fact)
        epoch, position = key
        if fact["kind"] == "delegation.background":
            payload = fact["payload"]
            starts[epoch, str(payload.get("task_id"))] = payload
            continue
        kinds = fact["payload"].get("kinds")
        tasks = fact["payload"].get("open")
        if isinstance(tasks, dict) and isinstance(position, int):
            remaining = {}
            details = []
            for task_id, kind in tasks.items():
                start = starts.get((epoch, task_id), {})
                call = str(start.get("tool_use_id") or "")
                name = start.get("summary") or task_id
                terminal = notices.get((epoch, task_id, call))
                if terminal and terminal[0] < position:
                    continue
                remaining[task_id] = kind
                if terminal:
                    _, notice, status = terminal
                    label = notice.get("stream_label") or name
                    details.append(f"{status.replace('_', ' ').capitalize()} · {label}")
                else:
                    details.append(f"{name} · No outcome recorded")
            sealed[key] = count_by_kind(remaining), details
        elif isinstance(kinds, Mapping):
            sealed[key] = {str(kind): int(count) for kind, count in kinds.items() if type(count) is int and count > 0}, []
    return sealed


def _set_pending(entry: dict[str, Any], sealed_kinds: _Seal | None, existing: Mapping[str, Any]) -> None:
    """What the turn end left running: its seal, with the provider's own agent count in place of the sealed one."""
    if sealed_kinds is None and "pending_background" in existing:
        entry["pending_background"] = existing["pending_background"]
        return
    pending = turn_pending(sealed_kinds, entry.get("pending_background_agents"))
    if pending is not None:
        entry["pending_background"] = pending


def turn_pending(sealed_kinds: _Seal | None, provider_agents: object) -> dict[str, Any] | None:
    original, details = sealed_kinds or ({}, [])
    kinds = dict(original)
    if type(provider_agents) is int:
        kinds.pop("subagent", None)
        if provider_agents > 0:
            kinds["subagent"] = provider_agents
    pending = pending_background(kinds)
    if pending and details and kinds == original:
        pending["details"] = details
    return pending


def pending_background(kinds: Mapping[str, int]) -> dict[str, Any] | None:
    """Work a turn end left running, counted by kind with the words every client shows."""
    count = sum(kinds.values())
    if count <= 0:
        return None
    return {"count": count, "kinds": dict(kinds), "summary": " and ".join(counted_kinds(kinds))}


def _turn_outcome(payload: Mapping[str, Any]) -> str:
    """Codex and Claude close completed, aborted, interrupted, or failed (`error`) turns."""
    raw = str(payload.get("outcome") or "").strip().lower()
    if raw in {"aborted", "interrupted", "error"}:
        return raw
    return "completed"


def last_turn(facts: list[dict[str, Any]], decorations: dict[str, dict[str, Any]]) -> dict[str, Any] | None:
    """The newest finished turn, with its anchor event when it is on the page."""
    latest_duration = None
    latest_end = None
    for fact in facts:
        kind = fact.get("kind")
        if kind == TURN_DURATION and isinstance(fact["payload"].get("duration_ms"), int):
            if latest_duration is None or fact["at"] > latest_duration["at"]:
                latest_duration = fact
        elif kind == TURN_END:
            if latest_end is None or (fact["at"], int(fact.get("source_position") or 0)) > (
                latest_end["at"],
                int(latest_end.get("source_position") or 0),
            ):
                latest_end = fact
    if latest_duration is None and latest_end is None:
        return None
    if latest_duration is not None and (latest_end is None or latest_duration["at"] >= latest_end["at"]):
        ended_at = latest_duration["at"].isoformat()
        event_id = next((eid for eid, turn in decorations.items() if turn.get("ended_at") == ended_at), None)
        anchored = decorations.get(event_id, {}) if event_id is not None else {}
        pending_bg = latest_duration["payload"].get("pending_background_agents")
        pending = turn_pending(_sealed_pending_by_position(facts).get(_fact_position(latest_duration)), pending_bg)
        return {
            "duration_ms": latest_duration["payload"]["duration_ms"],
            "ended_at": ended_at,
            "event_id": event_id,
            "outcome": anchored.get("outcome") or _turn_outcome(latest_duration["payload"]),
            **({"pending_background_agents": pending_bg} if type(pending_bg) is int and pending_bg > 0 else {}),
            **({"pending_background": pending} if pending is not None else {}),
        }
    assert latest_end is not None
    ended_at = latest_end["at"].isoformat()
    event_id = next((eid for eid, turn in decorations.items() if turn.get("ended_at") == ended_at), None)
    payload = latest_end["payload"]
    pending = turn_pending(_sealed_pending_by_position(facts).get(_fact_position(latest_end)), None)
    return {
        "duration_ms": int(payload["duration_ms"]) if isinstance(payload.get("duration_ms"), int) else 0,
        "ended_at": ended_at,
        "event_id": event_id,
        "outcome": _turn_outcome(payload),
        **({"pending_background": pending} if pending is not None else {}),
    }


def recap(facts: list[dict[str, Any]]) -> dict[str, Any] | None:
    """The provider's newest away recap; never synthesised."""
    latest = None
    for fact in facts:
        if fact.get("kind") != SESSION_RECAP:
            continue
        text = fact["payload"].get("text")
        if not isinstance(text, str) or not text.strip():
            continue
        if latest is None or fact["at"] > latest["at"]:
            latest = fact
    if latest is None:
        return None
    return {"text": latest["payload"]["text"], "at": latest["at"].isoformat()}


# Goal statuses after which no goal is being worked: OMP leaves goal mode
# (`cleared`), Codex and Antigravity record it `complete`, Antigravity
# `cancelled` when the user asked to stop.
GOAL_ENDED_STATUSES = frozenset({"cleared", "complete", "cancelled"})


def goal(facts: list[dict[str, Any]]) -> dict[str, Any] | None:
    """The goal the provider is working toward now (Codex, OMP or Antigravity `/goal`), from its newest goal fact.

    A newer fact that leaves goal mode, or says the goal is complete or
    cancelled, ends it: the transcript row that ended it says so instead.
    Never synthesised.
    """
    latest = None
    for fact in facts:
        if fact.get("kind") != SESSION_GOAL:
            continue
        if latest is None or fact["at"] > latest["at"]:
            latest = fact
    if latest is None:
        return None
    payload = latest["payload"]
    objective = payload.get("objective")
    status = payload.get("status")
    if not isinstance(objective, str) or not objective.strip() or not isinstance(status, str) or status in GOAL_ENDED_STATUSES:
        return None
    projected: dict[str, Any] = {"objective": objective, "status": status, "at": latest["at"].isoformat()}
    for key in ("tokens_used", "token_budget", "time_used_seconds"):
        value = payload.get(key)
        if type(value) is int:
            projected[key] = value
    return projected


def _normalize_checklist_status(raw: object) -> str | None:
    if not isinstance(raw, str):
        return None
    cleaned = raw.strip().lower()
    if not cleaned:
        return None
    if cleaned in {"done", "completed", "complete"}:
        return "completed"
    if cleaned in {"in_progress", "in-progress", "inprogress", "running", "active"}:
        return "in_progress"
    if cleaned in {"pending", "todo", "not_started", "queued"}:
        return "pending"
    if cleaned in {"skipped", "cancelled", "canceled", "abandoned"}:
        return "skipped"
    if cleaned in {"failed", "error"}:
        return "failed"
    if cleaned in {"deleted", "removed"}:
        return "deleted"
    return cleaned[:32]


def latest_user_turn_at(*candidates: datetime | str | None) -> datetime | None:
    """The newest sign the user started a turn.

    Longhouse records input it delivered; a message typed straight into the
    provider's terminal shows up only as the turn it started (or as a user
    row in the transcript). Whichever is newest is the user's last turn.
    """
    parsed = [at for at in (_parse_at(candidate) for candidate in candidates) if at is not None]
    return max(parsed, default=None)


def checklist(
    facts: list[dict[str, Any]],
    *,
    last_user_input_at: datetime | str | None = None,
    activity_state: str | None = None,
) -> dict[str, Any] | None:
    """Fold provider-authored checklist facts into the current session checklist.

    Supports both full-replacement checklists (Antigravity `update_steps`,
    Claude/Cursor `TodoWrite`, Codex `update_plan`, OpenCode `todowrite`, OMP
    `todo`) and incremental task updates (Claude `TaskCreate`/`TaskUpdate`).
    """
    relevant = sorted(
        (fact for fact in facts if fact.get("kind") == SESSION_CHECKLIST),
        key=lambda fact: (fact["at"], int(fact.get("source_position") or 0)),
    )
    if not relevant:
        return None

    items: list[dict[str, Any]] = []
    latest_fact: dict[str, Any] | None = None
    explanation: str | None = None
    truncated = False

    for fact in relevant:
        payload = fact["payload"]
        op = str(payload.get("op") or "").strip().lower()
        raw_items = payload.get("items")
        if op not in {"replace", "upsert"} or not isinstance(raw_items, list):
            continue

        if op == "replace":
            replaced: list[dict[str, Any]] = []
            for entry in raw_items:
                if not isinstance(entry, Mapping):
                    continue
                title = str(entry.get("title") or "").strip()
                if not title:
                    continue
                status = _normalize_checklist_status(entry.get("status")) or "pending"
                if status == "deleted":
                    continue
                item: dict[str, Any] = {"title": title, "status": status}
                item_id = entry.get("id")
                if isinstance(item_id, str) and item_id.strip():
                    item["id"] = item_id.strip()
                active_title = entry.get("active_title")
                if isinstance(active_title, str) and active_title.strip():
                    item["active_title"] = active_title.strip()
                group = entry.get("group")
                if isinstance(group, str) and group.strip():
                    item["group"] = group.strip()
                replaced.append(item)
            if not replaced:
                continue
            items = replaced
            latest_fact = fact
            raw_expl = payload.get("explanation")
            explanation = raw_expl.strip() if isinstance(raw_expl, str) and raw_expl.strip() else None
            truncated = bool(payload.get("truncated"))
            continue

        # Incremental upsert (e.g. Claude TaskCreate / TaskUpdate)
        applied_any = False
        for entry in raw_items:
            if not isinstance(entry, Mapping):
                continue
            item_id = entry.get("id")
            clean_id = item_id.strip() if isinstance(item_id, str) and item_id.strip() else None
            raw_title = entry.get("title")
            clean_title = raw_title.strip() if isinstance(raw_title, str) and raw_title.strip() else None
            status = _normalize_checklist_status(entry.get("status"))
            raw_active = entry.get("active_title")
            clean_active = raw_active.strip() if isinstance(raw_active, str) and raw_active.strip() else None
            raw_group = entry.get("group")
            clean_group = raw_group.strip() if isinstance(raw_group, str) and raw_group.strip() else None

            match_idx: int | None = None
            if clean_id is not None:
                match_idx = next((idx for idx, existing in enumerate(items) if existing.get("id") == clean_id), None)
            if match_idx is None and clean_title is not None:
                match_idx = next((idx for idx, existing in enumerate(items) if existing.get("title") == clean_title), None)

            if status == "deleted":
                if match_idx is not None:
                    items.pop(match_idx)
                    applied_any = True
                continue

            if match_idx is not None:
                existing = items[match_idx]
                if clean_title is not None:
                    existing["title"] = clean_title
                if status is not None:
                    existing["status"] = status
                if clean_active is not None:
                    existing["active_title"] = clean_active
                if clean_group is not None:
                    existing["group"] = clean_group
                applied_any = True
            elif clean_title is not None:
                new_item: dict[str, Any] = {
                    "title": clean_title,
                    "status": status or "pending",
                }
                if clean_id is not None:
                    new_item["id"] = clean_id
                if clean_active is not None:
                    new_item["active_title"] = clean_active
                if clean_group is not None:
                    new_item["group"] = clean_group
                items.append(new_item)
                applied_any = True

        if applied_any:
            latest_fact = fact
            if payload.get("truncated"):
                truncated = True

    if not items or latest_fact is None:
        return None

    done_count = sum(1 for item in items if item["status"] == "completed")
    in_progress_count = sum(1 for item in items if item["status"] == "in_progress")
    total_count = len(items)

    current_item = next((item for item in items if item["status"] == "in_progress"), None) or next(
        (item for item in items if item["status"] == "pending"),
        None,
    )
    current_title = (current_item.get("active_title") or current_item.get("title")) if current_item is not None else None

    updated_at_dt: datetime = latest_fact["at"]
    last_user_dt = _parse_at(last_user_input_at)
    newer_user_turn = last_user_dt is not None and last_user_dt > updated_at_dt
    all_terminal = all(item["status"] in _CHECKLIST_TERMINAL_STATUSES for item in items)

    if all_terminal:
        state = "stale" if newer_user_turn else "complete"
    elif newer_user_turn:
        newer_turn_ended = any(fact.get("kind") in {TURN_END, TURN_DURATION} and fact["at"] > last_user_dt for fact in facts)
        normalized_activity = (activity_state or "").strip().lower()
        is_live = normalized_activity in _CHECKLIST_LIVE_ACTIVITY_STATES
        state = "stale" if (newer_turn_ended or not is_live) else "active"
    else:
        state = "active"

    provider_tool = str(latest_fact["payload"].get("provider_tool") or "").strip() or None
    return {
        "items": items,
        "counts": {
            "total": total_count,
            "done": done_count,
            "in_progress": in_progress_count,
        },
        "current_title": current_title,
        "updated_at": updated_at_dt.isoformat(),
        "provider_tool": provider_tool,
        "explanation": explanation,
        "truncated": truncated,
        "state": state,
    }


def usage_latest(facts: list[dict[str, Any]], *, provider: str | None = None) -> dict[str, Any] | None:
    """The newest step usage: the last model response, which is what the next request starts from."""
    expected_provider = (provider or "").strip().lower() or None
    latest = None
    for fact in facts:
        if fact.get("kind") != STEP_USAGE or type(fact["payload"].get("output_tokens")) is not int:
            continue
        # Claude stamps its own error and system messages "<synthetic>": no
        # model answered, so it must not name the session's model or context.
        if str(fact["payload"].get("model") or "").startswith("<"):
            continue
        # Guard against subagent/nested provider bleed: if a step.usage fact
        # explicitly names a different harness than the session, skip it.
        fact_provider = (
            fact["payload"].get("provider").strip().lower()
            if isinstance(fact["payload"].get("provider"), str) and fact["payload"].get("provider").strip()
            else None
        )
        if expected_provider and fact_provider and fact_provider != expected_provider:
            continue
        if latest is None or fact["at"] > latest["at"]:
            latest = fact
    if latest is None:
        return None
    payload = latest["payload"]
    # The engine names the provider's own context accounting; facts written
    # before it did carry only Claude's input classes, whose sum is the same number.
    if type(payload.get("context_tokens")) is int:
        context_tokens = int(payload["context_tokens"])
    else:
        context_tokens = sum(
            int(payload[key])
            for key in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
            if type(payload.get(key)) is int
        )
    model = payload.get("model") if isinstance(payload.get("model"), str) else None
    effort = payload.get("effort") if isinstance(payload.get("effort"), str) else None
    native_provider = payload.get("native_provider") if isinstance(payload.get("native_provider"), str) else None
    fact_harness = provider or (payload.get("provider") if isinstance(payload.get("provider"), str) else None)
    parsed = parse_model_ref(fact_harness, model, raw_upstream=native_provider, raw_effort=effort) if model else None
    resolved_effort = effort or (parsed.effort if parsed else None)
    model_label = parsed.display_name if parsed and parsed.display_name else short_model_name(model)
    upstream_provider = parsed.display_route if parsed else visible_route_for_harness(fact_harness, native_provider)
    context_window = int(payload["context_window"]) if type(payload.get("context_window")) is int else None
    context_window_source = "native" if context_window is not None else None
    result: dict[str, Any] = {
        "model": model,
        "effort": resolved_effort,
        "context_tokens": context_tokens,
        "context_window": context_window,
        "context_window_source": context_window_source,
        "output_tokens": int(payload["output_tokens"]),
        "thinking_tokens": int(payload["thinking_tokens"]) if type(payload.get("thinking_tokens")) is int else None,
        "at": latest["at"].isoformat(),
        "label": usage_label(
            model,
            resolved_effort,
            context_tokens,
            context_window,
            model_label=model_label,
            upstream_provider=upstream_provider,
        ),
    }
    if model_label is not None:
        result["model_label"] = model_label
    if upstream_provider is not None:
        result["upstream_provider"] = upstream_provider
    return result


def short_model_name(raw: str | None) -> str | None:
    """Return the raw model id verbatim, stripping only an inline effort suffix."""
    return _canonical_short_model_name(raw)


def compact_tokens(tokens: int) -> str:
    """501447 → '501k', 900 → '900', 1_260_000 → '1.3M', 999_500 → '1.0M'."""
    thousands = int(tokens / 1_000 + 0.5)
    if thousands >= 1_000:
        return f"{tokens / 1_000_000:.1f}M"
    if tokens >= 1_000:
        return f"{thousands}k"
    return str(tokens)


def usage_label(
    model: str | None,
    effort: str | None,
    context_tokens: int,
    context_window: int | None,
    *,
    model_label: str | None = None,
    upstream_provider: str | None = None,
) -> str:
    """The one model/context line every client shows: 'opus 5 · high · 501k ctx'.

    With a provider-reported window it reads '25k/258k ctx'. Clients render it
    verbatim or read the structured fields when available.
    """
    display_model = (model_label or "").strip() or short_model_name(model)
    route = (upstream_provider or "").strip() or None
    effort_clean = (effort or "").strip() or None
    parts = [part for part in (display_model, route, effort_clean) if part]
    context = compact_tokens(context_tokens)
    if context_window:
        context = f"{context}/{compact_tokens(context_window)}"
    parts.append(f"{context} ctx")
    return " · ".join(parts)


def provider_titles(facts: list[dict[str, Any]]) -> list[str]:
    """Provider titles oldest first, so the first one is the one to freeze."""
    titled = [
        (int(fact.get("source_position") or 0), fact["payload"]["title"])
        for fact in facts
        if fact.get("kind") == SESSION_TITLE and isinstance(fact["payload"].get("title"), str) and fact["payload"]["title"].strip()
    ]
    titled.sort(key=lambda item: item[0])
    return [title for _, title in titled]


def _newest_fact(facts: list[dict[str, Any]], kind: str) -> dict[str, Any] | None:
    latest = None
    for fact in facts:
        if fact.get("kind") != kind:
            continue
        if latest is None or (
            (fact["at"], int(fact.get("source_position") or 0)) > (latest["at"], int(latest.get("source_position") or 0))
        ):
            latest = fact
    return latest


def project_session_hud(
    provider_facts: object = None,
    runtime_meta: Mapping[str, Any] | None = None,
    *,
    delegation: Any = None,
    base_hud: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    """Combine durable provider facts with live runtime metadata for session HUD surfaces."""
    norm_facts = provider_facts_from_rows(provider_facts)
    meta = dict(runtime_meta) if isinstance(runtime_meta, Mapping) else {}
    base = dict(base_hud) if isinstance(base_hud, Mapping) else {}
    harness = base.get("provider") if isinstance(base.get("provider"), str) else None

    usage_d = usage_latest(norm_facts, provider=harness)
    cost_fact = _newest_fact(norm_facts, SESSION_COST)
    cost_payload = cost_fact["payload"] if cost_fact is not None else {}

    rt_usage = meta.get("session_usage") if isinstance(meta.get("session_usage"), Mapping) else None
    rt_usage_at = _parse_at(meta.get("session_usage_at") or meta.get("observed_at"))
    base_usage = base.get("usage_latest") if isinstance(base.get("usage_latest"), Mapping) else None

    merged_usage: dict[str, Any] | None = None
    if usage_d is not None or rt_usage is not None or base_usage is not None:
        durable_at = _parse_at(usage_d["at"]) if usage_d is not None else None
        base_at = _parse_at(base_usage.get("at")) if base_usage is not None else None
        rt_ctx = rt_usage.get("context") if isinstance(rt_usage, Mapping) and isinstance(rt_usage.get("context"), Mapping) else {}

        rt_is_newer = False
        if rt_usage is not None:
            rt_is_newer = durable_at is None or (rt_usage_at is not None and rt_usage_at > durable_at)
        elif base_usage is not None and (durable_at is None or (base_at is not None and base_at > durable_at)):
            rt_is_newer = True

        # Keep usage_latest strictly observed from step.usage / runtime usage;
        # configured next-turn selections live on selected_model / selected_effort.
        model = (usage_d.get("model") if usage_d else None) or (base_usage.get("model") if base_usage else None)
        effort = (usage_d.get("effort") if usage_d else None) or (base_usage.get("effort") if base_usage else None)
        raw_upstream = (usage_d.get("upstream_provider") if usage_d else None) or (
            base_usage.get("upstream_provider") if isinstance(base_usage, Mapping) else None
        )
        parsed_hud = parse_model_ref(harness, model, raw_upstream=raw_upstream, raw_effort=effort) if model else None
        if effort is None and parsed_hud is not None:
            effort = parsed_hud.effort
        model_label = (usage_d.get("model_label") if usage_d else None) or (
            parsed_hud.display_name if parsed_hud and parsed_hud.display_name else short_model_name(model)
        )
        upstream_provider = (usage_d.get("upstream_provider") if usage_d else None) or (
            parsed_hud.display_route if parsed_hud else visible_route_for_harness(harness, raw_upstream)
        )

        base_window_raw = (
            int(base_usage["context_window"]) if base_usage is not None and type(base_usage.get("context_window")) is int else None
        )
        base_window_source = base_usage.get("context_window_source") if base_usage is not None else None
        base_native_window = base_window_raw if base_window_source != "derived" else None
        base_derived_window = base_window_raw if base_window_source == "derived" else None

        if rt_usage is not None and rt_is_newer:
            context_tokens = int(
                rt_ctx["tokens"] if type(rt_ctx.get("tokens")) is int else (usage_d["context_tokens"] if usage_d is not None else 0)
            )
            context_window = (
                int(rt_ctx["window"]) if type(rt_ctx.get("window")) is int else (usage_d.get("context_window") if usage_d else None)
            )
            at_dt = rt_usage_at or durable_at or datetime.now(UTC)
        elif rt_usage is None and base_usage is not None and rt_is_newer:
            context_tokens = int(base_usage.get("context_tokens") or 0)
            context_window = base_native_window if base_native_window is not None else (usage_d.get("context_window") if usage_d else None)
            at_dt = base_at or durable_at or datetime.now(UTC)
        elif usage_d is not None:
            context_tokens = int(usage_d["context_tokens"])
            context_window = usage_d.get("context_window")
            if context_window is None and type(rt_ctx.get("window")) is int:
                context_window = int(rt_ctx["window"])
            elif context_window is None and base_native_window is not None:
                context_window = base_native_window
            at_dt = durable_at or rt_usage_at or datetime.now(UTC)
        else:
            context_tokens = (
                int(base_usage["context_tokens"]) if base_usage is not None and type(base_usage.get("context_tokens")) is int else 0
            )
            context_window = base_native_window
            at_dt = base_at or datetime.now(UTC)

        output_tokens = (
            int(usage_d["output_tokens"])
            if usage_d is not None
            else (int(base_usage["output_tokens"]) if base_usage is not None and type(base_usage.get("output_tokens")) is int else 0)
        )
        thinking_tokens = (
            usage_d.get("thinking_tokens")
            if usage_d is not None
            else (base_usage.get("thinking_tokens") if base_usage is not None else None)
        )
        context_window_source: str | None = "native" if context_window is not None else None
        if context_window is None:
            from zerg.services.session_state_contract import infer_context_window

            derived_window = infer_context_window(
                base.get("provider") if isinstance(base.get("provider"), str) else None,
                model,
                context_tokens,
            )
            if derived_window is not None:
                context_window = derived_window
                context_window_source = "derived"
            elif base_derived_window is not None:
                context_window = base_derived_window
                context_window_source = "derived"
        rt_pct = _as_float(rt_ctx.get("percent"))
        base_pct = _as_float(base_usage.get("used_percent")) if base_usage is not None else None
        compaction_threshold: int | None = None
        for candidate in (
            rt_ctx.get("compaction_threshold") if isinstance(rt_ctx, Mapping) else None,
            rt_ctx.get("auto_compact_window") if isinstance(rt_ctx, Mapping) else None,
            usage_d.get("compaction_threshold") if usage_d else None,
            base_usage.get("compaction_threshold") if isinstance(base_usage, Mapping) else None,
        ):
            if type(candidate) is int and candidate > 0:
                compaction_threshold = int(candidate)
                break
        # Keep used_percent strictly anchored to context_window when a separate
        # compaction_threshold would otherwise make provider-reported percent
        # measure a different denominator (e.g. Claude's 500k auto-compact cap
        # on a 1M context window). Otherwise preserve provider-reported percent
        # when context_window is derived or no tokens were observed yet.
        has_distinct_compaction_cap = (
            compaction_threshold is not None and context_window is not None and compaction_threshold != context_window
        )
        used_percent: float | None = None
        if (
            context_window
            and context_window > 0
            and (has_distinct_compaction_cap or (context_window_source == "native" and context_tokens > 0))
        ):
            used_percent = round((context_tokens / context_window) * 100.0, 1)
        elif rt_is_newer and rt_pct is not None:
            used_percent = rt_pct
        elif base_pct is not None and rt_is_newer:
            used_percent = base_pct
        elif rt_pct is not None and context_tokens == rt_ctx.get("tokens"):
            used_percent = rt_pct
        elif context_window and context_window > 0:
            used_percent = round((context_tokens / context_window) * 100.0, 1)

        cost_usd: float | None = None
        for candidate in (
            rt_usage.get("cost_usd") if isinstance(rt_usage, Mapping) else None,
            cost_payload.get("cost_usd"),
            cost_payload.get("total_cost_usd"),
            base_usage.get("cost_usd") if isinstance(base_usage, Mapping) else None,
        ):
            parsed_cost = _as_float(candidate)
            if parsed_cost is not None:
                cost_usd = parsed_cost
                break

        cumulative_duration_ms: int | None = None
        for candidate in (
            cost_payload.get("cumulative_duration_ms"),
            cost_payload.get("total_duration_ms"),
            rt_usage.get("cumulative_duration_ms") if isinstance(rt_usage, Mapping) else None,
            base_usage.get("cumulative_duration_ms") if isinstance(base_usage, Mapping) else None,
        ):
            if type(candidate) is int and candidate >= 0:
                cumulative_duration_ms = candidate
                break
        if (
            cumulative_duration_ms is None
            and isinstance(rt_usage, Mapping)
            and type(rt_usage.get("started_at")) is int
            and rt_usage_at is not None
        ):
            elapsed = int(round(rt_usage_at.timestamp() * 1000)) - int(rt_usage["started_at"])
            if elapsed >= 0:
                cumulative_duration_ms = elapsed

        rate_limits = None
        raw_rate_limits = (
            rt_usage.get("rate_limits")
            if isinstance(rt_usage, Mapping) and isinstance(rt_usage.get("rate_limits"), list)
            else (
                base_usage.get("rate_limits")
                if isinstance(base_usage, Mapping) and isinstance(base_usage.get("rate_limits"), list)
                else None
            )
        )
        if isinstance(raw_rate_limits, list):
            rate_limits = []
            for entry in raw_rate_limits:
                if not isinstance(entry, Mapping):
                    continue
                normalized_entry = dict(entry)
                if "percent_used" in normalized_entry:
                    parsed_pct = _as_float(normalized_entry.get("percent_used"))
                    if parsed_pct is None:
                        normalized_entry.pop("percent_used", None)
                    else:
                        normalized_entry["percent_used"] = parsed_pct
                rate_limits.append(normalized_entry)

        merged_usage = {
            "model": model,
            "model_label": model_label,
            "upstream_provider": upstream_provider,
            "effort": effort,
            "context_tokens": context_tokens,
            "context_window": context_window,
            "context_window_source": context_window_source,
            "compaction_threshold": compaction_threshold,
            "output_tokens": output_tokens,
            "thinking_tokens": thinking_tokens,
            "used_percent": used_percent,
            "cost_usd": cost_usd,
            "cumulative_duration_ms": cumulative_duration_ms,
            "rate_limits": rate_limits,
            "at": at_dt.isoformat(),
            "label": usage_label(
                model,
                effort,
                context_tokens,
                context_window,
                model_label=model_label,
                upstream_provider=upstream_provider,
            ),
        }

    rt_mode = str(meta.get("permission_mode") or "").strip() or None
    rt_mode_at = _parse_at(meta.get("permission_mode_at") or meta.get("observed_at"))
    fact_mode_row = _newest_fact(norm_facts, SESSION_PERMISSION_MODE)
    fact_mode = str(fact_mode_row["payload"].get("permission_mode") or "").strip() or None if fact_mode_row else None
    permission_mode = fact_mode
    if rt_mode is not None and (fact_mode_row is None or (rt_mode_at is not None and rt_mode_at >= fact_mode_row["at"])):
        permission_mode = rt_mode
    if permission_mode is None and isinstance(base.get("permission_mode"), str) and base["permission_mode"].strip():
        permission_mode = base["permission_mode"].strip()

    titles = provider_titles(norm_facts)
    provider_title = titles[-1].strip() if titles else (base.get("provider_title") if isinstance(base.get("provider_title"), str) else None)

    wt_fact = _newest_fact(norm_facts, SESSION_WORKTREE)
    worktree: dict[str, Any] | None = None
    if wt_fact is not None:
        wt_payload = wt_fact["payload"]
        if wt_payload.get("active") is not False:
            candidate_wt: dict[str, Any] = {}
            for canonical_key, aliases in (
                ("name", ("name", "worktree_name")),
                ("branch", ("branch", "worktree_branch")),
                ("path", ("path", "worktree_path")),
                ("original_cwd", ("original_cwd",)),
                ("original_branch", ("original_branch",)),
            ):
                for alias in aliases:
                    val = wt_payload.get(alias)
                    if isinstance(val, str) and val.strip():
                        candidate_wt[canonical_key] = val.strip()
                        break
            if candidate_wt:
                worktree = candidate_wt
    elif isinstance(base.get("worktree"), Mapping):
        worktree = dict(base["worktree"])

    session_crons: list[dict[str, Any]] = []
    if isinstance(meta.get("session_crons"), list):
        session_crons = [dict(c) for c in meta["session_crons"] if isinstance(c, Mapping)]
    elif isinstance(base.get("session_crons"), list):
        session_crons = [dict(c) for c in base["session_crons"] if isinstance(c, Mapping)]
    if not session_crons:
        crons_by_id: dict[str, dict[str, Any]] = {}
        scheduled_facts = sorted(
            (fact for fact in norm_facts if fact.get("kind") == DELEGATION_SCHEDULED),
            key=lambda fact: (fact["at"], int(fact.get("source_position") or 0)),
        )
        for fact in scheduled_facts:
            payload = fact["payload"]
            cron_id = str(payload.get("id") or payload.get("task_id") or "").strip()
            if not cron_id:
                continue
            action = str(payload.get("action") or "create").strip().lower()
            if action in {"delete", "cancel", "remove"}:
                crons_by_id.pop(cron_id, None)
                continue
            schedule = str(payload.get("schedule") or payload.get("cron") or "").strip()
            if not schedule and cron_id in crons_by_id:
                schedule = str(crons_by_id[cron_id].get("schedule") or "")
            recurring = (
                payload["recurring"]
                if isinstance(payload.get("recurring"), bool)
                else (str(payload.get("cron_kind") or "").strip().lower() == "recurring")
            )
            entry: dict[str, Any] = {
                "id": cron_id,
                "schedule": schedule or "scheduled",
                "recurring": recurring,
            }
            prompt = payload.get("prompt")
            if isinstance(prompt, str) and prompt.strip():
                entry["prompt"] = prompt.strip()
            crons_by_id[cron_id] = entry
        session_crons = list(crons_by_id.values())

    pending_background_agent_count = 0
    delegation_state = getattr(delegation, "state", None)
    delegation_items = getattr(delegation, "items", None)
    delegation_kinds = getattr(delegation, "kinds", None)
    if delegation_state == "pending":
        if isinstance(delegation_items, list):
            pending_background_agent_count = sum(1 for item in delegation_items if getattr(item, "kind", None) in {"subagent", "teammate"})
        elif isinstance(delegation_kinds, Mapping):
            pending_background_agent_count = int(delegation_kinds.get("subagent") or 0) + int(delegation_kinds.get("teammate") or 0)
    elif delegation_state == "unknown":
        waiting_fact = _newest_fact(norm_facts, DELEGATION_WAITING)
        latest_duration = _newest_fact(norm_facts, TURN_DURATION)
        waiting_count = None
        if waiting_fact is not None:
            raw_count = waiting_fact["payload"].get("count")
            raw_pending = waiting_fact["payload"].get("pending_background_agents")
            waiting_count = raw_count if type(raw_count) is int else (raw_pending if type(raw_pending) is int else None)
        if waiting_fact is not None and waiting_count is not None:
            if latest_duration is None or waiting_fact["at"] >= latest_duration["at"]:
                pending_background_agent_count = max(0, waiting_count)
        elif type(base.get("pending_background_agent_count")) is int:
            pending_background_agent_count = max(0, int(base["pending_background_agent_count"]))

    return {
        "usage_latest": merged_usage,
        "permission_mode": permission_mode,
        "provider_title": provider_title,
        "worktree": worktree,
        "session_crons": session_crons,
        "pending_background_agent_count": pending_background_agent_count,
    }


__all__ = [
    "DELEGATION_WAITING",
    "SESSION_CHECKLIST",
    "SESSION_COST",
    "SESSION_GOAL",
    "SESSION_PERMISSION_MODE",
    "SESSION_RECAP",
    "SESSION_TITLE",
    "SESSION_WORKTREE",
    "TURN_DURATION",
    "STEP_USAGE",
    "checklist",
    "goal",
    "last_turn",
    "project_session_hud",
    "provider_facts_from_rows",
    "provider_titles",
    "recap",
    "session_provider_facts",
    "turn_ends_by_event",
    "usage_label",
    "usage_latest",
]
