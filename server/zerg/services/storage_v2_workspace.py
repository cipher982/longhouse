"""Canonical workspace projection for storage-v2 sessions."""

from __future__ import annotations

import asyncio
import hashlib
import json
import re
from collections import Counter
from collections.abc import Mapping
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from typing import Any
from uuid import UUID

from fastapi import HTTPException
from fastapi import status

from zerg.auth.media_url_tokens import MEDIA_URL_TOKEN_PARAMETER
from zerg.auth.media_url_tokens import MediaUrlTokenError
from zerg.auth.media_url_tokens import media_url_token
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.config import get_settings
from zerg.routers.agents_storage_v2 import read_storage_v2_session_events_page
from zerg.services.agent_heartbeat_health import machine_transport_health_from_catalog_rows
from zerg.services.background_tasks import BackgroundTasks
from zerg.services.background_tasks import task_notification_entries
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.catalog_read_gateway import machine_heartbeats
from zerg.services.catalog_read_gateway import resolve_session_alias
from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.fidelity_canary import canary as fidelity_canary
from zerg.services.live_catalog_timeline import read_live_catalog_session
from zerg.services.session_input_links import input_origins_by_event
from zerg.services.session_input_links import input_receipts_from_rows
from zerg.services.session_input_links import session_input_receipts
from zerg.services.session_provider_facts import checklist as project_checklist
from zerg.services.session_provider_facts import goal as project_goal
from zerg.services.session_provider_facts import last_turn
from zerg.services.session_provider_facts import latest_user_turn_at
from zerg.services.session_provider_facts import project_session_hud
from zerg.services.session_provider_facts import provider_facts_from_rows
from zerg.services.session_provider_facts import recap
from zerg.services.session_provider_facts import session_provider_facts
from zerg.services.session_provider_facts import turn_ends_by_event
from zerg.services.tool_presentation import DESCRIPTION_IS_INTENT
from zerg.services.tool_presentation import project_tool_presentation
from zerg.services.tool_presentation import resolve_call_text
from zerg.services.transcript_lite import DETAIL_FULL
from zerg.services.transcript_lite import DETAIL_LITE
from zerg.services.transcript_lite import DETAIL_MODES
from zerg.services.transcript_lite import lite_workspace
from zerg.storage_v2.contracts import decode_render_detail_cursor_token
from zerg.storage_v2.contracts import render_detail_cursor_token
from zerg.storage_v2.tool_starts import is_tool_start
from zerg.storage_v2.tool_starts import running_tool_start_call_ids
from zerg.utils.server_timing import ServerTimingRecorder

_SESSION_DETAIL_CATALOG_TIMEOUT_SECONDS = 4.25
_SYNC_WARNING_REASONS = frozenset(
    {
        "storage_v2_outbox_unreadable",
        "ship_stalled",
        "spool_dead",
    }
)


def _session_sync_warning(*, owner_id: int, device_id: str | None) -> dict[str, object] | None:
    """Return a sync warning when the session's host has broken or stalled transcript shipping."""

    if not device_id:
        return None
    try:
        payload = machine_heartbeats(
            owner_id=owner_id,
            device_id=device_id,
            recent_after=None,
            limit=1,
        )
    except CatalogReadError:
        return None
    summaries, _total = machine_transport_health_from_catalog_rows(payload.get("heartbeats", []), limit=1)
    if not summaries:
        return None
    summary = summaries[0]
    if summary.is_stale or summary.is_offline:
        return None
    active_reasons = set(summary.reasons or [])
    if summary.status_reason:
        active_reasons.add(summary.status_reason)
    if not (active_reasons & _SYNC_WARNING_REASONS):
        return None
    is_broken = summary.status == "broken" or "storage_v2_outbox_unreadable" in active_reasons
    return {
        "status": "broken" if is_broken else "degraded",
        "device_id": summary.device_id,
        "headline": (f"Transcript sync broken on {summary.device_id}" if is_broken else f"Transcript sync stalled on {summary.device_id}"),
        "detail": summary.status_summary,
    }


# Engine media references encode the provider source position of the line that
# mentioned the image: `inline_data_url:{source_position}:{line_sha}:{index}`.
_INLINE_MEDIA_REF_PREFIX = "inline_data_url:"
_INLINE_MEDIA_REF_PARTS = 4


def _media_ref_source_position(ref_key: object) -> int | None:
    """The provider source position a media reference was stamped with, if known.

    References written by the legacy backfill carry no position, and an image
    that cannot be placed on a line cannot be placed on a row; it is left out of
    the served projection rather than attached to a guess.
    """
    if not isinstance(ref_key, str) or not ref_key.startswith(_INLINE_MEDIA_REF_PREFIX):
        return None
    parts = ref_key.split(":")
    if len(parts) != _INLINE_MEDIA_REF_PARTS:
        return None
    try:
        return int(parts[1])
    except ValueError:
        return None


def _media_url(sha256: str, *, owner_id: int) -> str:
    """One media URL carrying its own scoped read credential.

    An image renders inside a document, so the request cannot carry a header.
    The credential is a signature over this owner, this blob and an expiry:
    enough for the browser route to resolve the owner, and nothing that a
    leaked URL turns into account access.
    """

    path = f"/api/media/{sha256}/blob"
    try:
        token = media_url_token(owner_id=owner_id, sha256=sha256)
    except MediaUrlTokenError:
        # A host with no signing secret still serves the object; readers then
        # need an ambient credential, which is what they needed before the URL
        # could carry one.
        return path
    return f"{path}?{MEDIA_URL_TOKEN_PARAMETER}={token}"


def _served_media_ref(ref: dict[str, object], *, source_position: int, owner_id: int) -> dict[str, object]:
    """One media reference in the shape the clients already render."""
    media_hash = str(ref.get("media_hash") or "")
    thumb_hash = ref.get("thumb_hash")
    return {
        "sha256": media_hash,
        "media_state": "present" if ref.get("media_state") == "present" else "missing",
        "mime_type": ref.get("mime_type"),
        "byte_size": ref.get("byte_size"),
        "blob_url": _media_url(media_hash, owner_id=owner_id),
        # The preview is an ordinary content-addressed object, so it is served
        # by the same route - and cached just as hard.
        "thumb_url": _media_url(thumb_hash, owner_id=owner_id) if isinstance(thumb_hash, str) and thumb_hash else None,
        # Intrinsic size, so a row can reserve its layout before the bytes land.
        "width": ref.get("width"),
        "height": ref.get("height"),
        "source_path": None,
        "source_offset": source_position,
        "json_pointer": None,
        "original_kind": "inline_data_url",
    }


def _media_refs_by_owner(refs: list[dict[str, object]], *, owner_id: int) -> dict[tuple[str, int], list[dict[str, object]]]:
    """Group session media refs by the event that owns each image.

    A media reference is stamped with the provider source position of the line
    that mentioned the image, which is the position the engine stamps on the
    render record parsed from that same line. One line can carry several events,
    so the subordinal-zero event owns the line's media; a sibling event shares
    the line, not the image.
    """
    by_owner: dict[tuple[str, int], list[dict[str, object]]] = {}
    for ref in refs:
        if not isinstance(ref, dict):
            continue
        envelope_id = ref.get("envelope_id")
        position = _media_ref_source_position(ref.get("ref_key"))
        if not isinstance(envelope_id, str) or position is None:
            continue
        by_owner.setdefault((envelope_id, position), []).append(_served_media_ref(ref, source_position=position, owner_id=owner_id))
    return by_owner


def _media_refs_for_event(event: dict[str, object], by_owner: dict[tuple[str, int], list[dict[str, object]]]) -> list[dict[str, object]]:
    """The media the event at this position owns, or nothing."""
    if not by_owner:
        return []
    locator = event.get("raw_locator")
    if not isinstance(locator, dict) or locator.get("event_subordinal") != 0:
        return []
    # Zero is the first line of a transcript, so it is a position like any
    # other; only a missing one means the event cannot own an image.
    position = locator.get("source_position")
    if not isinstance(position, int):
        return []
    return by_owner.get((str(locator.get("source_envelope_id")), position), [])


_WAITING_BG_RE = re.compile(r"^Waiting for (\d+) background agents? to finish$")


def _parse_ts(value: object) -> datetime | None:
    if isinstance(value, datetime):
        return value if value.tzinfo is not None else value.replace(tzinfo=UTC)
    if not isinstance(value, str) or not value:
        return None
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None
    return parsed if parsed.tzinfo is not None else parsed.replace(tzinfo=UTC)


def _index_facts_by_position(facts: list[dict[str, object]]) -> dict[int, dict[str, dict[str, Any]]]:
    indexed: dict[int, dict[str, dict[str, Any]]] = {}
    for fact in facts:
        pos = fact.get("source_position")
        kind = fact.get("kind")
        payload = fact.get("payload")
        if type(pos) is not int or not isinstance(kind, str) or not isinstance(payload, Mapping):
            continue
        indexed.setdefault(pos, {})[kind] = dict(payload)
    return indexed


def _fact_tool_intent(pos_facts: Mapping[str, Mapping[str, Any]], tool_call_id: str | None) -> str | None:
    fact = pos_facts.get("tool.intent")
    if not isinstance(fact, Mapping):
        return None
    items = fact.get("items")
    if isinstance(items, list):
        if tool_call_id:
            for item in items:
                if isinstance(item, Mapping) and str(item.get("tool_call_id") or "") == tool_call_id:
                    intent = item.get("intent")
                    if isinstance(intent, str) and intent.strip():
                        return intent.strip()
        elif len(items) == 1 and isinstance(items[0], Mapping):
            intent = items[0].get("intent")
            if isinstance(intent, str) and intent.strip():
                return intent.strip()
    if tool_call_id and fact.get("tool_call_id") and str(fact.get("tool_call_id")) != tool_call_id:
        return None
    intent = fact.get("intent")
    return intent.strip() if isinstance(intent, str) and intent.strip() else None


def _format_api_error_text(payload: Mapping[str, Any]) -> str:
    attempt = payload.get("retry_attempt")
    max_retries = payload.get("max_retries")
    error_text = str(payload.get("error") or payload.get("details") or "Provider API error").strip()
    if type(attempt) is int and type(max_retries) is int:
        return f"API error (retry {attempt}/{max_retries}): {error_text}"
    return f"API error: {error_text}"


def _event_projection(
    event: dict[str, object],
    *,
    session_id: UUID,
    closed: bool,
    provider: str | None,
    completed_tool_call_ids: set[str],
    cursor_run_ended: bool,
    input_origin: dict[str, object] | None = None,
    turn_end: dict[str, object] | None = None,
    media_refs: list[dict[str, object]] | None = None,
    facts_by_pos: Mapping[int, Mapping[str, Mapping[str, Any]]] | None = None,
    attached_api_error_positions: set[int] | None = None,
    tool_outcomes: Mapping[str, str] | None = None,
    background_tasks: BackgroundTasks | None = None,
) -> dict[str, object]:
    event_id = str(event["event_id"])
    tool_call_id = str(event["tool_call_id"]) if event.get("tool_call_id") else None
    item_facts = event.get("item") if isinstance(event.get("item"), Mapping) else {}
    tool_call_state = None
    if event.get("tool_name"):
        # The result row's outcome decides a paired call; a result row without
        # an id still knows its own.
        outcome = (tool_outcomes or {}).get(tool_call_id or "") or (item_facts.get("outcome") if event.get("role") == "tool" else None)
        if outcome == "failed":
            tool_call_state = "failed"
        elif outcome == "background":
            tool_call_state = (background_tasks or BackgroundTasks()).call_state(tool_call_id, closed=closed)
        else:
            tool_call_state = (
                "completed" if tool_call_id in completed_tool_call_ids or cursor_run_ended else ("dropped" if closed else "running")
            )
    locator = event.get("raw_locator")
    pos = locator.get("source_position") if isinstance(locator, Mapping) and type(locator.get("source_position")) is int else None
    subordinal = locator.get("event_subordinal") if isinstance(locator, Mapping) else None
    pos_facts = facts_by_pos.get(pos, {}) if (pos is not None and facts_by_pos is not None) else {}

    presentation = project_tool_presentation(
        event.get("tool_name"),
        event.get("tool_input_json"),
        provider=provider,
    )
    call_text: dict[str, str | None] = {"tool_intent": None, "tool_intent_source": None, "tool_target": None}
    if presentation is not None:
        tool_name = str(event.get("tool_name"))
        # Provider-authored purpose wins over anything derived from arguments.
        # The engine's item intent is already authored (OMP block intent or
        # `i`, Antigravity toolSummary, guarded `description`). Claude's
        # tool.intent fact reads description/intent on any tool, so it counts
        # only where description is the purpose.
        raw_item_intent = item_facts.get("intent")
        fact_intent = _fact_tool_intent(pos_facts, tool_call_id) if tool_name.lower() in DESCRIPTION_IS_INTENT else None
        call_text = resolve_call_text(
            presentation,
            provider_intents=(raw_item_intent if isinstance(raw_item_intent, str) else None, fact_intent),
            task_summaries=background_tasks.summaries if background_tasks is not None else None,
        )

    message_phase: str | None = None
    if event.get("role") == "assistant" and not event.get("tool_name"):
        phase_fact = pos_facts.get("message.phase")
        if isinstance(phase_fact, Mapping) and phase_fact.get("phase") in {"commentary", "final_answer"}:
            message_phase = str(phase_fact["phase"])
        elif item_facts.get("phase") == "commentary":
            message_phase = "commentary"
        elif item_facts.get("phase") == "final":
            message_phase = "final_answer"

    reasoning_withheld = False
    if event.get("interaction_kind") == "provider_reasoning":
        thinking_fact = pos_facts.get("step.thinking")
        if (
            item_facts.get("visibility") == "withheld"
            # Stored renders before engine parser v5 carry the literal text.
            or event.get("content_text") == "Thinking:\n[Reasoning withheld]"
            or (isinstance(thinking_fact, Mapping) and thinking_fact.get("withheld") is True and int(thinking_fact.get("chars") or 0) == 0)
        ):
            reasoning_withheld = True

    task_notification: dict[str, Any] | None = None
    waiting_background_agents: int | None = None
    if event.get("interaction_kind") == "provider_notification":
        tn_fact = pos_facts.get("delegation.task_notification")
        if isinstance(tn_fact, Mapping):
            task_notification = dict(tn_fact)
            if background_tasks is not None:
                task_notification = background_tasks.enrich(task_notification, event.get("content_text"))
        waiting_fact = pos_facts.get("delegation.waiting")
        if isinstance(waiting_fact, Mapping) and type(waiting_fact.get("count")) is int:
            waiting_background_agents = int(waiting_fact["count"])
        else:
            match = _WAITING_BG_RE.fullmatch(str(event.get("content_text") or "").strip())
            if match is not None:
                waiting_background_agents = int(match.group(1))

    api_error: dict[str, Any] | None = None
    if subordinal in {0, None} and pos is not None:
        api_err_fact = pos_facts.get("step.api_error")
        if isinstance(api_err_fact, Mapping):
            api_error = dict(api_err_fact)
            if attached_api_error_positions is not None:
                attached_api_error_positions.add(pos)

    return {
        "kind": "event",
        "session_id": str(session_id),
        "timestamp": event["timestamp"],
        "event": {
            "id": event_id,
            "cursor": event["cursor"],
            "role": event["role"],
            "content_text": event.get("content_text"),
            "interaction_kind": event.get("interaction_kind"),
            "item": event.get("item"),
            "raw_content_text": None,
            "input_origin": input_origin,
            "turn_end": turn_end,
            "tool_name": event.get("tool_name"),
            "tool_input_json": event.get("tool_input_json"),
            "tool_output_text": event.get("tool_output_text"),
            "tool_output_truncated": False,
            "tool_output_original_chars": None,
            "tool_call_id": tool_call_id,
            "tool_presentation": presentation,
            **call_text,
            "message_phase": message_phase,
            "reasoning_withheld": reasoning_withheld,
            "task_notification": task_notification,
            "waiting_background_agents": waiting_background_agents,
            "api_error": api_error,
            "timestamp": event["timestamp"],
            "in_active_context": event.get("branch_kind") != "abandoned",
            "branch_id": None,
            "is_head_branch": event.get("branch_kind") != "abandoned",
            "event_origin": "durable",
            "provisional_state": None,
            "provisional_cursor": None,
            "provisional_complete": False,
            "reconciled_event_id": None,
            "tool_call_state": tool_call_state,
            "media_refs": media_refs or [],
        },
        "action": None,
        "continued_from_session_id": None,
        "continuation_kind": None,
        "origin_label": None,
        "parent_origin_label": None,
        "parent_continuation_kind": None,
        "branched_from_event_id": None,
    }


def transcript_revision(session: object) -> int:
    """The commit that last changed anything this session's transcript rows show.

    It is the one coordinate a client compares to decide whether the rows it
    holds are older than the server's (control-plane spec
    transcript-revision-sync.md). Reading it from the session read that comes
    before a page read makes it a lower bound on that page's rows. 0 means no
    transcript write yet (a control-only session), which is still an answer.
    """
    state = getattr(session, "session_state", None)
    transcript = getattr(state, "transcript", None)
    value = getattr(transcript, "transcript_revision", None)
    return int(value) if isinstance(value, int) and not isinstance(value, bool) else 0


def _filter_subagent_queue_operations(
    *,
    items: list[dict[str, object]],
    events: list[dict[str, object]],
    facts: list[dict[str, object]],
    session: Any,
) -> list[dict[str, object]]:
    """Filter Claude subagent-owned queue-operation notices off the parent timeline."""
    if str(getattr(session, "provider", "") or "").strip().lower() != "claude":
        return items
    parent_tool_call_ids: set[str] = {
        str(event["tool_call_id"]) for event in events if event.get("role") in {"assistant", "tool"} and event.get("tool_call_id")
    }
    known_child_ids: set[str] = set()
    for fact in facts:
        kind = fact.get("kind")
        payload = fact.get("payload")
        if not isinstance(payload, Mapping):
            continue
        if kind == "delegation.task_notification":
            entries_in_fact = task_notification_entries(payload)
            for entry in entries_in_fact:
                if str(entry.get("stream_kind") or "").strip().lower() == "agent":
                    tid = entry.get("task_id")
                    if isinstance(tid, str) and tid.strip():
                        known_child_ids.add(tid.strip())
                if str(entry.get("source") or "").strip().lower() != "queue_operation":
                    tuid = entry.get("tool_use_id")
                    if isinstance(tuid, str) and tuid.strip():
                        parent_tool_call_ids.add(tuid.strip())
        elif kind == "delegation.spawn":
            spawn_children = payload.get("children")
            if isinstance(spawn_children, list):
                for child in spawn_children:
                    if not isinstance(child, Mapping):
                        continue
                    ptci = child.get("parent_tool_call_id")
                    if isinstance(ptci, str) and ptci.strip():
                        parent_tool_call_ids.add(ptci.strip())
                    psid = child.get("provider_session_id")
                    if isinstance(psid, str) and psid.strip():
                        known_child_ids.add(psid.strip())
        elif kind == "tool.intent":
            tci = payload.get("tool_call_id")
            if isinstance(tci, str) and tci.strip():
                parent_tool_call_ids.add(tci.strip())
            intent_items = payload.get("items")
            if isinstance(intent_items, list):
                for entry in intent_items:
                    if isinstance(entry, Mapping):
                        etci = entry.get("tool_call_id")
                        if isinstance(etci, str) and etci.strip():
                            parent_tool_call_ids.add(etci.strip())
    delegation_state = getattr(getattr(session, "session_state", None), "delegation", None)
    if delegation_state is not None:
        for d_item in (delegation_state.items or []) + (delegation_state.recent_items or []):
            if getattr(d_item, "kind", None) in {"subagent", "teammate"} and getattr(d_item, "id", None):
                known_child_ids.add(str(d_item.id))

    if not known_child_ids:
        return items
    owned_items: list[dict[str, object]] = []
    for item in items:
        ev = item.get("event")
        tn = ev.get("task_notification") if isinstance(ev, Mapping) else None
        if isinstance(tn, Mapping) and tn.get("source") == "queue_operation":
            entries = task_notification_entries(tn)
            if entries and all(
                isinstance(entry.get("tool_use_id"), str)
                and entry["tool_use_id"].strip()
                and entry["tool_use_id"].strip() not in parent_tool_call_ids
                and str(entry.get("stream_kind") or "").strip().lower() != "agent"
                and str(entry.get("task_id") or "").strip() not in known_child_ids
                for entry in entries
            ):
                continue
        owned_items.append(item)
    return owned_items


def _workspace_envelope(
    *,
    owner_id: int,
    session_id: UUID,
    session,
    session_commit_seq: str,
    branch_mode: str,
    anchor: str,
    cursor: str | None,
    storage: dict[str, object] | None,
    page: dict[str, object] | None,
    receipts: list[dict[str, object]],
    facts: list[dict[str, object]] | None = None,
    media_refs: list[dict[str, object]] | None = None,
    sync_warning: dict[str, object] | None = None,
) -> dict[str, object]:
    """Build one workspace shape; archive readiness only controls its event page."""

    control_only = storage is None
    facts = facts or []
    items, turn_ends = _page_items(
        owner_id=owner_id,
        session_id=session_id,
        session=session,
        anchor=anchor,
        cursor=cursor,
        page=page,
        receipts=receipts,
        facts=facts,
        media_refs=media_refs,
    )
    events = page.get("events") if page is not None else []
    latest_event_id = str(events[-1]["event_id"]) if events else None
    fingerprint_payload = {
        "session_commit_seq": session_commit_seq,
        "storage_commit_seq": storage.get("commit_seq") if storage is not None else None,
        "control_only": control_only,
        "generation_id": page.get("generation_id") if page is not None else None,
        "latest_event_id": latest_event_id,
        "next_cursor": page.get("next_cursor") if page is not None else None,
    }
    fingerprint = hashlib.sha256(json.dumps(fingerprint_payload, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    session_json = session.model_dump(mode="json")
    session_json["input_receipts"] = receipts
    session_json["last_turn"] = last_turn(facts, turn_ends)
    session_json["recap"] = recap(facts)
    session_json["goal"] = project_goal(facts)
    session_json["sync_warning"] = sync_warning
    session_state_obj = getattr(session, "session_state", None)
    last_user_ts = latest_user_turn_at(
        getattr(session_state_obj, "last_user_input_at", None),
        getattr(getattr(session_state_obj, "turn", None), "started_at", None),
    )
    for event in reversed(events):
        if event.get("role") == "user" and event.get("interaction_kind") not in {
            "compaction_boundary",
            "provider_notification",
            "provider_reasoning",
        }:
            last_user_ts = latest_user_turn_at(last_user_ts, event.get("timestamp"))
            break
    activity_obj = getattr(session_state_obj, "activity", None)
    session_json["checklist"] = project_checklist(
        facts,
        last_user_input_at=last_user_ts,
        activity_state=getattr(activity_obj, "state", None),
    )
    session_json["selected_model"] = getattr(session, "selected_model", None)
    session_json["selected_effort"] = getattr(session, "selected_effort", None)
    hud = project_session_hud(
        facts,
        None,
        delegation=getattr(getattr(session, "session_state", None), "delegation", None),
        fallback_model=session_json["selected_model"],
        base_hud=session_json,
    )
    session_json["usage_latest"] = hud["usage_latest"]
    session_json["permission_mode"] = hud["permission_mode"]
    session_json["provider_title"] = hud["provider_title"]
    session_json["worktree"] = hud["worktree"]
    session_json["session_crons"] = hud["session_crons"]
    session_json["pending_background_agent_count"] = hud["pending_background_agent_count"]
    storage_session = storage.get("session") if storage is not None else None
    return {
        "session": session_json,
        # The server's transcript revision, also when the projection is
        # skipped: the one number a page compares with what it holds.
        "transcript_revision": transcript_revision(session),
        "thread": {
            "root_session_id": str(session_id),
            "head_session_id": str(session_id),
            "sessions": [session_json],
        },
        "projection": _projection(
            session_id=session_id,
            session=session,
            branch_mode=branch_mode,
            anchor=anchor,
            cursor=cursor,
            page=page,
            items=items,
        ),
        "workspace_revision": {
            "latest_event_id": latest_event_id,
            "latest_session_updated_at": storage_session.get("updated_at") if isinstance(storage_session, dict) else None,
            "latest_runtime_signal_at": None,
            "runtime_version_sum": 0,
            "pause_request_count": 0,
            "pause_request_fingerprint": None,
            "managed_control_count": 1 if session.capabilities.live_control_available or session.capabilities.can_start_turn else 0,
            "managed_control_fingerprint": None,
            "live_preview_updated_at": None,
            "thread_session_count": 1,
            "fingerprint": fingerprint,
        },
        "control_only": control_only,
    }


def _page_items(
    *,
    owner_id: int,
    session_id: UUID,
    session,
    anchor: str,
    cursor: str | None,
    page: dict[str, object] | None,
    receipts: list[dict[str, object]],
    facts: list[dict[str, object]],
    media_refs: list[dict[str, object]] | None,
) -> tuple[list[dict[str, object]], dict[str, dict[str, object]]]:
    """Project one transcript page into served items, and the turn ends it used."""

    input_origins = input_origins_by_event(receipts, session_id, owner_id)
    media_by_owner = _media_refs_by_owner(media_refs or [], owner_id=owner_id)
    events = page.get("events") if page is not None else []
    if not isinstance(events, list) or any(not isinstance(event, dict) for event in events):
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="The render projection is invalid.")
    completed_tool_call_ids = {str(event["tool_call_id"]) for event in events if event.get("role") == "tool" and event.get("tool_call_id")}
    # A provisional start has no result row until the turn ends; one an
    # earlier batch or later activity has passed is finished.
    running_starts = running_tool_start_call_ids(events)
    completed_tool_call_ids |= {
        str(event["tool_call_id"])
        for event in events
        if event.get("tool_call_id") and is_tool_start(event.get("item")) and str(event["tool_call_id"]) not in running_starts
    }
    tool_outcomes = {
        str(event["tool_call_id"]): str(event["item"]["outcome"])
        for event in events
        if event.get("role") == "tool"
        and event.get("tool_call_id")
        and isinstance(event.get("item"), Mapping)
        and isinstance(event["item"].get("outcome"), str)
    }
    background_tasks = BackgroundTasks.from_facts(facts)
    session_run = getattr(getattr(session, "session_state", None), "run", None)
    cursor_run_ended = getattr(session, "provider", None) == "cursor" and getattr(session_run, "lifecycle", None) == "ended"
    total = int(page.get("total") or 0) if page is not None else 0
    # Only the newest page can vouch that a fact later than all of its events
    # belongs to the turn that ended on its last reply.
    # A start-anchored page that reached the newest event (a delta read) is the
    # tail too.
    page_is_tail = (
        (anchor == "tail" and cursor is None)
        or (page is not None and len(events) >= total)
        or (anchor == "start" and page is not None and page.get("has_more") is False)
    )
    turn_ends = turn_ends_by_event(facts, events, page_is_tail=page_is_tail)
    facts_by_pos = _index_facts_by_position(facts)
    attached_api_error_positions: set[int] = set()
    projected_with_ts: list[tuple[datetime, int, dict[str, object]]] = []
    for index, event in enumerate(events):
        projected_item = _event_projection(
            event,
            session_id=session_id,
            closed=session.runtime_display.lifecycle == "closed",
            provider=getattr(session, "provider", None),
            completed_tool_call_ids=completed_tool_call_ids,
            cursor_run_ended=cursor_run_ended,
            input_origin=input_origins.get(str(event["event_id"])),
            turn_end=turn_ends.get(str(event["event_id"])),
            media_refs=_media_refs_for_event(event, media_by_owner),
            facts_by_pos=facts_by_pos,
            attached_api_error_positions=attached_api_error_positions,
            tool_outcomes=tool_outcomes,
            background_tasks=background_tasks,
        )
        ev_ts = _parse_ts(event.get("timestamp")) or datetime.fromtimestamp(0, tz=UTC)
        projected_with_ts.append((ev_ts, index, projected_item))

    event_timestamps = [ts for ts, _idx, _item in projected_with_ts if ts is not None]
    if event_timestamps:
        min_ts = min(event_timestamps)
        max_ts = max(event_timestamps)
        for fact_index, fact in enumerate(facts):
            if fact.get("kind") != "step.api_error":
                continue
            pos = fact.get("source_position")
            if type(pos) is not int or pos in attached_api_error_positions:
                continue
            fact_at = _parse_ts(fact.get("at"))
            if fact_at is None:
                continue
            if page_is_tail:
                if fact_at < min_ts:
                    continue
            elif fact_at < min_ts or fact_at > max_ts:
                continue
            payload = fact.get("payload")
            if not isinstance(payload, Mapping):
                continue
            iso_ts = fact_at.isoformat()
            projected_with_ts.append(
                (
                    fact_at,
                    len(events) + fact_index,
                    {
                        "kind": "event",
                        "session_id": str(session_id),
                        "timestamp": iso_ts,
                        "event": {
                            "id": f"fact:api_error:{pos}",
                            "cursor": None,
                            "role": "system",
                            "content_text": _format_api_error_text(payload),
                            "interaction_kind": "provider_notification",
                            "raw_content_text": None,
                            "input_origin": None,
                            "turn_end": None,
                            "tool_name": None,
                            "tool_input_json": None,
                            "tool_output_text": None,
                            "tool_output_truncated": False,
                            "tool_output_original_chars": None,
                            "tool_call_id": None,
                            "tool_presentation": None,
                            "tool_intent": None,
                            "tool_intent_source": None,
                            "message_phase": None,
                            "reasoning_withheld": False,
                            "task_notification": None,
                            "waiting_background_agents": None,
                            "api_error": dict(payload),
                            "timestamp": iso_ts,
                            "in_active_context": True,
                            "branch_id": None,
                            "is_head_branch": True,
                            "event_origin": "durable",
                            "provisional_state": None,
                            "provisional_cursor": None,
                            "provisional_complete": False,
                            "reconciled_event_id": None,
                            "tool_call_state": None,
                            "media_refs": [],
                        },
                        "action": None,
                        "continued_from_session_id": None,
                        "continuation_kind": None,
                        "origin_label": None,
                        "parent_origin_label": None,
                        "parent_continuation_kind": None,
                        "branched_from_event_id": None,
                    },
                )
            )
    if len(projected_with_ts) > len(events):
        projected_with_ts.sort(key=lambda entry: (entry[0], entry[1]))
    items = [entry[2] for entry in projected_with_ts]

    # A Monitor's events share a task id and carry no status: the event text
    # is what tells one copy of an event from a different event.
    def _notice_key(entry: Mapping[str, Any]) -> tuple[str, str, str]:
        return (str(entry["task_id"]), str(entry.get("status") or ""), str(entry.get("event") or ""))

    # Counted, not a set: a Monitor repeats its text, and each user-row copy
    # stands for exactly one queued copy.
    rich_user_keys = Counter(
        _notice_key(entry)
        for item in items
        for entry in task_notification_entries((item.get("event") or {}).get("task_notification"))
        if entry.get("source") in {"user", "user_message"} and entry.get("task_id")
    )
    if rich_user_keys:
        deduped_items: list[dict[str, object]] = []
        for item in items:
            ev = item.get("event")
            tn = ev.get("task_notification") if isinstance(ev, Mapping) else None
            if isinstance(tn, Mapping) and tn.get("source") == "queue_operation":
                entries = task_notification_entries(tn)
                if entries and all(entry.get("task_id") and rich_user_keys[_notice_key(entry)] > 0 for entry in entries):
                    for entry in entries:
                        rich_user_keys[_notice_key(entry)] -= 1
                    continue
            deduped_items.append(item)
        items = deduped_items

    # Claude writes queue-operation task-notifications for subagent-owned
    # background shells/monitors into the parent JSONL. Filter them at
    # projection time (keeping the parser line-local) iff the notice carries a
    # tool_use_id that belongs to no parent tool call and does not name a child
    # agent completion.
    items = _filter_subagent_queue_operations(items=items, events=events, facts=facts, session=session)

    return items, turn_ends


def _projection(
    *,
    session_id: UUID,
    session,
    branch_mode: str,
    anchor: str,
    cursor: str | None,
    page: dict[str, object] | None,
    items: list[dict[str, object]],
) -> dict[str, object]:
    """The served projection for one page: the shape `/events` and `/projection` return."""

    total = int(page.get("total") or 0) if page is not None else 0
    return {
        "root_session_id": str(session_id),
        "focus_session_id": str(session_id),
        "head_session_id": str(session_id),
        "path_session_ids": [str(session_id)],
        "items": items,
        "total": total,
        "page_offset": (max(0, total - len(items)) if anchor == "tail" and cursor is None else 0),
        "branch_mode": branch_mode,
        "abandoned_events": int(page.get("abandoned_events") or 0) if page is not None else 0,
        "generation_id": page.get("generation_id") if page is not None else None,
        "next_cursor": page.get("next_cursor") if page is not None else None,
        "has_more": page.get("has_more") is True if page is not None else False,
        "transcript_revision": transcript_revision(session),
    }


async def build_storage_v2_workspace(
    *,
    session_id: UUID,
    owner_id: int,
    branch_mode: str,
    limit: int,
    cursor: str | None = None,
    anchor: str = "tail",
    timing: ServerTimingRecorder | None = None,
    detail: str = DETAIL_FULL,
    include_projection: bool = True,
) -> dict[str, object] | None:
    """Return a storage-v2 workspace, including live control-only sessions.

    ``include_projection=False`` skips the transcript page (its manifest and
    render object reads): the header, HUD and the top-level
    ``transcript_revision`` are the same, the projection is empty. A page that
    already holds its transcript refreshes this way and reads transcript pages
    only when that revision moves (catalog-read-path.md).

    ``detail="lite"`` returns tool bodies as their collapsed previews (see
    ``transcript_lite``); ``read_storage_v2_event_bodies`` returns them in full.

    A managed control lease is useful only if the session remains openable.  A
    provider may not yet have a transcript source, however, so its first
    workspace is allowed to be an empty, explicitly control-only projection.
    """

    if branch_mode not in {"head", "all"}:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="branch_mode must be one of: head, all")
    if anchor not in {"start", "tail"}:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="anchor must be one of: start, tail")
    if detail not in DETAIL_MODES:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="detail must be one of: full, lite")
    workspace = await _build_storage_v2_workspace(
        session_id=session_id,
        owner_id=owner_id,
        branch_mode=branch_mode,
        limit=limit,
        cursor=cursor,
        anchor=anchor,
        timing=timing,
        include_projection=include_projection,
    )
    if workspace is None or detail == DETAIL_FULL:
        return workspace
    return lite_workspace(workspace)


async def _read_session_and_storage(
    catalogd,
    session_id: UUID,
    *,
    owner_id: int,
    timing: ServerTimingRecorder,
    with_page: bool,
) -> tuple[object, str, dict[str, object] | None]:
    """The session shell and its storage read, issued together.

    Both precede the transcript page, so the facts and revision they carry stay
    a lower bound on the page's rows; neither depends on the other. Run in
    series they cost the sum of two catalog reads on every open and every
    `/events` page (live p50 39 ms and 30 ms). The storage read matters only
    when the session exists, so its failure is ignored when the session is
    absent, exactly as when it was never issued.

    Without a page (``with_page=False``, a header refresh) the storage read
    skips the per-position turn facts and media refs only a page joins.
    """

    storage_params: dict[str, object] = {"session_id": str(session_id)}
    if not with_page:
        storage_params["scope"] = "header"

    async def read_session():
        with timing.span("catalog_session"):
            return await asyncio.to_thread(read_live_catalog_session, session_id, owner_id=owner_id)

    async def read_storage():
        with timing.span("storage_manifest"):
            return await catalogd.call(
                "storage.session.read.v2",
                storage_params,
                timeout_seconds=_SESSION_DETAIL_CATALOG_TIMEOUT_SECONDS,
            )

    session_result, storage_result = await asyncio.gather(read_session(), read_storage(), return_exceptions=True)
    if isinstance(session_result, CatalogReadError):
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="The session catalog is unavailable."
        ) from session_result
    if isinstance(session_result, BaseException):
        raise session_result
    session, _provider_alias, session_commit_seq = session_result
    if session is None:
        return None, session_commit_seq, None
    if isinstance(storage_result, (CatalogRemoteError, CatalogUnavailable)):
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="The session catalog is unavailable."
        ) from storage_result
    if isinstance(storage_result, BaseException):
        raise storage_result
    return session, session_commit_seq, storage_result


async def _resolve_storage_v2_session(
    catalogd,
    session_id: UUID,
    *,
    owner_id: int,
    timing: ServerTimingRecorder,
    with_page: bool = True,
) -> tuple[UUID, object, str, dict[str, object] | None, dict[str, object] | None] | None:
    """Resolve a requested id (or its alias) to a served session.

    Returns ``(session_id, session, session_commit_seq, storage, storage_result)``
    where ``storage`` is the found storage read or None for a session without
    durable history yet, and None when nothing is served under this id.
    """

    alias_resolution_attempted = False
    while True:
        session, session_commit_seq, storage_result = await _read_session_and_storage(
            catalogd, session_id, owner_id=owner_id, timing=timing, with_page=with_page
        )
        storage = storage_result if storage_result is not None and storage_result.get("found") is True else None
        storage_session = storage.get("session") if storage is not None else None
        retired = isinstance(storage_session, dict) and (
            storage_session.get("raw_state") == "retired" or storage_session.get("render_state") == "retired"
        )
        if (session is None or retired) and not alias_resolution_attempted:
            alias_resolution_attempted = True
            try:
                alias_result = await asyncio.to_thread(resolve_session_alias, str(session_id), owner_id=owner_id)
            except CatalogReadError:
                alias_result = {}
            alias_session_id = alias_result.get("session_id") if alias_result.get("found") is True else None
            try:
                resolved_session_id = UUID(str(alias_session_id)) if alias_session_id else None
            except ValueError:
                resolved_session_id = None
            if resolved_session_id is not None and resolved_session_id != session_id:
                session_id = resolved_session_id
                continue
        if session is None or retired:
            return None
        if storage is None:
            if not (
                getattr(session, "origin_kind", None) == "console"
                or session.capabilities.live_control_available
                or session.capabilities.can_start_turn
            ):
                return None
        elif not isinstance(storage_session, dict) or str(storage_session.get("owner_id")) != str(owner_id):
            raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail=f"Session {session_id} not found")
        return session_id, session, session_commit_seq, storage, storage_result


async def _session_provenance(
    catalogd,
    session_id: UUID,
    storage_result: dict[str, object] | None,
) -> tuple[list[dict[str, object]], list[dict[str, object]]]:
    """Input receipts and provider facts, from the storage read when it carries them.

    Provenance rides the session read (coalesced and exempt from the catalog
    read lane); separate list calls were rejected as "read lane is full" on a
    busy hosted catalog and the page silently lost its facts. Older catalogs
    without the keys, and control-only sessions, fall back to the RPCs.
    """

    if storage_result is not None and "provider_facts" in storage_result and "input_receipts" in storage_result:
        return input_receipts_from_rows(storage_result.get("input_receipts")), provider_facts_from_rows(
            storage_result.get("provider_facts")
        )
    receipts, facts = await asyncio.gather(
        session_input_receipts(catalogd, session_id),
        session_provider_facts(catalogd, session_id),
    )
    return receipts, facts


def _catalogd_or_unavailable():
    catalogd = get_catalogd_client()
    if catalogd is None and not get_settings().testing:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="The session catalog is unavailable.")
    return catalogd


async def _build_storage_v2_workspace(
    *,
    session_id: UUID,
    owner_id: int,
    branch_mode: str,
    limit: int,
    cursor: str | None,
    anchor: str,
    timing: ServerTimingRecorder | None,
    include_projection: bool = True,
) -> dict[str, object] | None:
    catalogd = _catalogd_or_unavailable()
    if catalogd is None:
        return None
    timing = timing or ServerTimingRecorder()
    resolved = await _resolve_storage_v2_session(catalogd, session_id, owner_id=owner_id, timing=timing, with_page=include_projection)
    if resolved is None:
        return None
    session_id, session, session_commit_seq, storage, storage_result = resolved

    async def _maybe_read_page() -> dict[str, object] | None:
        if storage is None or not include_projection:
            return None
        return await read_storage_v2_session_events_page(
            session_id=session_id,
            owner_id=str(owner_id),
            cursor=cursor,
            anchor=anchor,
            limit=limit,
            branch_mode=branch_mode,
            timing=timing,
        )

    page, (receipts, facts), sync_warning = await asyncio.gather(
        _maybe_read_page(),
        _session_provenance(catalogd, session_id, storage),
        asyncio.to_thread(_session_sync_warning, owner_id=owner_id, device_id=getattr(session, "device_id", None)),
    )
    # Media rides the same coalesced session read as the facts above; a
    # catalog that predates the key simply has no images to place. Media
    # tokens are minted per row; without rows there is nothing to place.
    media_refs = storage_result.get("media_refs") if storage is not None and storage_result is not None else None
    envelope = _workspace_envelope(
        owner_id=owner_id,
        session_id=session_id,
        session=session,
        session_commit_seq=session_commit_seq,
        branch_mode=branch_mode,
        anchor=anchor,
        cursor=cursor,
        storage=storage,
        page=page,
        receipts=receipts,
        facts=facts,
        media_refs=media_refs if isinstance(media_refs, list) and page is not None else [],
        sync_warning=sync_warning,
    )
    fidelity_canary.observe_workspace(envelope)
    return envelope


async def build_storage_v2_projection(
    *,
    session_id: UUID,
    owner_id: int,
    branch_mode: str,
    limit: int,
    cursor: str | None = None,
    anchor: str = "tail",
) -> dict[str, object] | None:
    """Return only a workspace's ``projection``: the transcript page and its items.

    `/events` and `/projection` serve this and nothing else, so they skip the
    session header, HUD, checklist and revision fingerprint the full workspace
    computes. The reads and the page are the workspace's own, so the
    projection is identical to ``build_storage_v2_workspace(...)["projection"]``.
    """

    if branch_mode not in {"head", "all"}:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="branch_mode must be one of: head, all")
    if anchor not in {"start", "tail"}:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="anchor must be one of: start, tail")
    catalogd = _catalogd_or_unavailable()
    if catalogd is None:
        return None
    timing = ServerTimingRecorder()
    resolved = await _resolve_storage_v2_session(catalogd, session_id, owner_id=owner_id, timing=timing)
    if resolved is None:
        return None
    session_id, session, _session_commit_seq, storage, storage_result = resolved
    page = (
        await read_storage_v2_session_events_page(
            session_id=session_id,
            owner_id=str(owner_id),
            cursor=cursor,
            anchor=anchor,
            limit=limit,
            branch_mode=branch_mode,
            timing=timing,
        )
        if storage is not None
        else None
    )
    receipts, facts = await _session_provenance(catalogd, session_id, storage)
    media_refs = storage_result.get("media_refs") if storage is not None and storage_result is not None else None
    items, _turn_ends = _page_items(
        owner_id=owner_id,
        session_id=session_id,
        session=session,
        anchor=anchor,
        cursor=cursor,
        page=page,
        receipts=receipts,
        facts=facts,
        media_refs=media_refs if isinstance(media_refs, list) and page is not None else [],
    )
    return _projection(
        session_id=session_id,
        session=session,
        branch_mode=branch_mode,
        anchor=anchor,
        cursor=cursor,
        page=page,
        items=items,
    )


# Enough for one tool interaction (its call and its result) plus neighbours.
EVENT_BODIES_MAX = 20


async def read_storage_v2_event_bodies(
    *,
    session_id: UUID,
    owner_id: int,
    cursors: list[str],
) -> dict[str, object]:
    """Return full tool bodies for events named by their transcript cursors.

    Each cursor is the event's own ``cursor`` from a transcript page. The read
    pages backwards from just past that event (the same order key with the next
    subordinal), so the newest event before the bound is the event itself, and
    the catalog needs no single-event lookup.
    """

    if not cursors:
        return {"events": [], "missing": []}
    if len(cursors) > EVENT_BODIES_MAX:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=f"At most {EVENT_BODIES_MAX} cursors per request.")
    try:
        session, _alias, _seq = await asyncio.to_thread(read_live_catalog_session, session_id, owner_id=owner_id)
    except CatalogReadError as exc:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="The session catalog is unavailable.") from exc
    if session is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail=f"Session {session_id} not found")
    provider = getattr(session, "provider", None)

    async def read_one(token: str) -> dict[str, object] | None:
        try:
            decoded = decode_render_detail_cursor_token(token)
        except ValueError as exc:
            raise HTTPException(status_code=status.HTTP_422_UNPROCESSABLE_ENTITY, detail="Invalid event cursor.") from exc
        if decoded.session_id != session_id:
            raise HTTPException(status_code=status.HTTP_422_UNPROCESSABLE_ENTITY, detail="Cursor belongs to a different session.")
        if decoded.event_subordinal >= (1 << 32) - 1:
            return None
        bound = render_detail_cursor_token(replace(decoded, event_subordinal=decoded.event_subordinal + 1))
        try:
            page = await read_storage_v2_session_events_page(
                session_id=session_id,
                owner_id=str(owner_id),
                cursor=bound,
                anchor="tail",
                limit=1,
                branch_mode="all",
            )
        except HTTPException as exc:
            # A re-rendered session no longer has this cursor's generation:
            # report it missing so the rest of the batch still answers.
            if exc.status_code == status.HTTP_409_CONFLICT:
                return None
            raise
        events = page.get("events") if isinstance(page, dict) else None
        event = events[-1] if isinstance(events, list) and events else None
        if not isinstance(event, dict) or event.get("cursor") != token:
            return None
        return {
            "id": str(event["event_id"]),
            "cursor": token,
            "content_text": event.get("content_text"),
            "tool_name": event.get("tool_name"),
            "tool_input_json": event.get("tool_input_json"),
            "tool_output_text": event.get("tool_output_text"),
            "tool_presentation": project_tool_presentation(
                event.get("tool_name"),
                event.get("tool_input_json"),
                provider=provider,
            ),
        }

    unique = list(dict.fromkeys(cursors))
    results = await asyncio.gather(*(read_one(token) for token in unique))
    return {
        "events": [result for result in results if result is not None],
        "missing": [token for token, result in zip(unique, results, strict=True) if result is None],
    }


__all__ = ["DETAIL_LITE", "EVENT_BODIES_MAX", "build_storage_v2_projection", "build_storage_v2_workspace", "read_storage_v2_event_bodies"]
