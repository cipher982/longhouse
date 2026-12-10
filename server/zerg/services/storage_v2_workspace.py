"""Canonical workspace projection for storage-v2 sessions."""

from __future__ import annotations

import asyncio
import hashlib
import json
import logging
import re
from bisect import bisect_left
from collections.abc import Mapping
from dataclasses import dataclass
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any
from typing import cast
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
from zerg.services.session_input_links import served_input_receipts
from zerg.services.session_input_links import session_input_receipts
from zerg.services.session_input_links import split_engine_suffixes
from zerg.services.session_provider_facts import checklist as project_checklist
from zerg.services.session_provider_facts import goal as project_goal
from zerg.services.session_provider_facts import last_turn
from zerg.services.session_provider_facts import latest_user_turn_at
from zerg.services.session_provider_facts import project_session_hud
from zerg.services.session_provider_facts import provider_facts_from_rows
from zerg.services.session_provider_facts import recap
from zerg.services.session_provider_facts import session_provider_facts
from zerg.services.session_provider_facts import turn_ends_by_event
from zerg.services.session_runtime import run_end_is_failure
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

logger = logging.getLogger(__name__)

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


def _served_api_error(
    payload: Mapping[str, Any],
    *,
    provider: object = None,
    machine: object = None,
    slept: tuple[datetime, datetime] | None = None,
) -> dict[str, Any]:
    """An API error as a row serves it: a request the provider gave up on also says what kind of failure it was.

    ``slept`` is the machine's sleep the error fell in (or just after). It
    decides a vague class (server, network, other) but never hides a clear one
    such as a usage limit or a rejected sign-in.
    """

    served = dict(payload)
    if payload.get("terminal") is True:
        from zerg.services.provider_failure import describe_failure

        words = " ".join(str(payload.get(key) or "") for key in ("error", "details", "error_type", "code"))
        description = describe_failure(
            words,
            status_code=payload.get("status_code"),
            slept=slept is not None,
            provider=provider,
            machine=machine,
        )
        served["failure_class"] = description["failure_class"]
        served["code"] = description["code"]
        served["headline"] = description["headline"]
        served["sentence"] = description["sentence"]
        if description["failure_class"] == "machine_slept" and slept is not None:
            # When the reply was cut, not when the provider wrote it down.
            served["cut_off_at"] = slept[0].isoformat()
    return served


_COMPACTION_COUNT_KEYS = ("pre_tokens", "post_tokens", "tokens_saved", "duration_ms", "replacement_items")


def served_compaction(fact: object) -> dict[str, Any] | None:
    """The ``context.compaction`` fact at a compaction row's position, as clients read it.

    ``micro`` is Claude's microcompact (old tool output cleared, conversation
    kept); every other compaction replaces the conversation with a summary.
    """

    if not isinstance(fact, Mapping):
        return None
    served: dict[str, Any] = {key: fact[key] for key in _COMPACTION_COUNT_KEYS if type(fact.get(key)) is int}
    trigger = fact.get("trigger")
    if isinstance(trigger, str) and trigger.strip():
        served["trigger"] = trigger.strip().lower()
    served["micro"] = fact.get("boundary_kind") == "microcompact"
    return served


def _is_provider_written_error(event: Mapping[str, object], api_error: Mapping[str, Any]) -> bool:
    """Whether an assistant row is the CLI's own error line written in place of a reply.

    Claude writes "API Error: Your computer went to sleep mid-response..." as an
    assistant message (``isApiErrorMessage``, model ``<synthetic>``). The model
    never said it, so it is served as a notice, not a reply.
    """

    if event.get("role") != "assistant" or api_error.get("terminal") is not True:
        return False
    text = " ".join(str(event.get("content_text") or "").split())
    error = " ".join(str(api_error.get("error") or "").split())
    return bool(text) and text == error


def _format_api_error_text(payload: Mapping[str, Any]) -> str:
    if isinstance(payload.get("headline"), str):
        return f"{payload['headline']}: {str(payload.get('error') or '').strip()}"
    attempt = payload.get("retry_attempt")
    max_retries = payload.get("max_retries")
    error_text = str(payload.get("error") or payload.get("details") or "Provider API error").strip()
    if type(attempt) is int and type(max_retries) is int:
        return f"API error (retry {attempt}/{max_retries}): {error_text}"
    return f"API error: {error_text}"


def served_user_text(
    event: Mapping[str, object],
    input_origin: dict[str, object] | None,
) -> tuple[object, dict[str, object] | None]:
    """A user row's text without what the engine appended, and its image count as data.

    Stored renders keep the provider's text (raw lines are evidence); this read
    serves the user's own words for every row, old ones included, so no client
    parses prompt text. Text that carried an attachment block was delivered by
    Longhouse, so the row has an input origin even when no receipt links it.
    """
    content_text = event.get("content_text")
    if event.get("role") != "user" or not isinstance(content_text, str):
        return content_text, input_origin
    text, image_count = split_engine_suffixes(content_text)
    if image_count == 0:
        return text, input_origin
    origin = (
        dict(input_origin)
        if input_origin
        else {"authored_via": "longhouse", "origin": "user", "session_input_id": None, "client_request_id": None}
    )
    origin.setdefault("attachments", [])
    origin.setdefault("attachment_urls", [])
    origin["attachment_count"] = max(int(origin.get("attachment_count") or 0), image_count)
    return text, origin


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
    machine: str | None = None,
    sleeps: list[tuple[datetime, datetime]] | None = None,
) -> dict[str, object]:
    event_id = str(event["event_id"])
    content_text, input_origin = served_user_text(event, input_origin)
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

    compaction = served_compaction(pos_facts.get("context.compaction")) if event.get("interaction_kind") == "compaction_boundary" else None

    api_error: dict[str, Any] | None = None
    role = event["role"]
    interaction_kind = event.get("interaction_kind")
    if subordinal in {0, None} and pos is not None:
        api_err_fact = pos_facts.get("step.api_error")
        if isinstance(api_err_fact, Mapping):
            api_error = _served_api_error(
                api_err_fact,
                provider=provider,
                machine=machine,
                slept=_sleep_covering(_parse_ts(event.get("timestamp")), sleeps or []),
            )
            if attached_api_error_positions is not None:
                attached_api_error_positions.add(pos)
            if _is_provider_written_error(event, api_err_fact):
                role = "system"
                interaction_kind = "provider_notification"

    return {
        "kind": "event",
        "session_id": str(session_id),
        "timestamp": event["timestamp"],
        "event": {
            "id": event_id,
            "cursor": event["cursor"],
            "role": role,
            "content_text": content_text,
            "interaction_kind": interaction_kind,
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
            "compaction": compaction,
            "machine_sleep": None,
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
    machine_sleeps: list[tuple[datetime, datetime]] | None = None,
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
        machine_sleeps=machine_sleeps,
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
    session_json["input_receipts"] = served_input_receipts(receipts)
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
    root_sid = str(getattr(session, "thread_root_session_id", None) or session_id)
    head_sid = str(getattr(session, "thread_head_session_id", None) or session_id)
    return {
        "session": session_json,
        # The server's transcript revision, also when the projection is
        # skipped: the one number a page compares with what it holds.
        "transcript_revision": transcript_revision(session),
        "thread": {
            "root_session_id": root_sid,
            "head_session_id": head_sid,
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
            root_session_id=root_sid,
            head_session_id=head_sid,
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


_LIVE_AGENT_DELEGATION_KINDS = frozenset({"subagent", "agent", "teammate", "workflow"})


def _live_pending_agent_count(session: object) -> int:
    """Count live pending delegated agents (never shells or monitors) on a session."""
    session_state = getattr(session, "session_state", None)
    delegation = getattr(session_state, "delegation", None)
    if delegation is None or getattr(delegation, "state", None) != "pending":
        return 0
    items = getattr(delegation, "items", None)
    if isinstance(items, list):
        agent_count = sum(
            1
            for item in items
            if not getattr(item, "internal", False) and str(getattr(item, "kind", "") or "").strip().lower() in _LIVE_AGENT_DELEGATION_KINDS
        )
        if agent_count > 0:
            return agent_count
    kinds = getattr(delegation, "kinds", None)
    if isinstance(kinds, Mapping):
        kind_count = sum(
            int(amount)
            for kind, amount in kinds.items()
            if str(kind).strip().lower() in _LIVE_AGENT_DELEGATION_KINDS and isinstance(amount, int) and amount > 0
        )
        if kind_count > 0:
            return kind_count
    return 0


def _notice_item(
    *, session_id: UUID, event_id: str, at: datetime, content_text: str, api_error: dict[str, Any] | None
) -> dict[str, object]:
    """A provider notice row the transcript does not hold as an event of its own (an API error fact, a failed turn)."""

    iso_ts = at.isoformat()
    return {
        "kind": "event",
        "session_id": str(session_id),
        "timestamp": iso_ts,
        "event": {
            "id": event_id,
            "cursor": None,
            "role": "system",
            "content_text": content_text,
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
            "api_error": dict(api_error) if api_error is not None else None,
            "machine_sleep": None,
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
    }


def _sleep_item(*, session_id: UUID, slept_at: datetime, woke_at: datetime, machine: str | None) -> dict[str, object]:
    """A row saying the session's machine was asleep; clients format the times in local time."""

    minutes = max(1, round((woke_at - slept_at).total_seconds() / 60))
    hours, rest = divmod(minutes, 60)
    duration = f"{minutes} min" if hours == 0 else (f"{hours} h" if rest == 0 else f"{hours} h {rest} min")
    name = machine or "The machine"
    item = _notice_item(
        session_id=session_id,
        event_id=f"sleep:{slept_at.isoformat()}",
        at=slept_at,
        content_text=f"{name} was asleep for {duration}",
        api_error=None,
    )
    cast(dict[str, object], item["event"])["machine_sleep"] = {
        "machine": machine,
        "slept_at": slept_at.isoformat(),
        "woke_at": woke_at.isoformat(),
    }
    return item


def _failed_turn_notice(
    receipt: Mapping[str, Any],
    *,
    machine: str | None = None,
    sleeps: list[tuple[datetime, datetime]] | None = None,
) -> tuple[datetime, datetime, dict[str, Any], str] | None:
    """(sent, failed, api_error payload, text) for a Console turn that ended on a provider failure, else None."""

    from zerg.services.provider_failure import describe_failure

    if receipt.get("turn_state") != "failed" and (receipt.get("turn") or {}).get("state") != "failed":
        return None
    try:
        error = json.loads(str(receipt.get("error_json") or "{}"))
    except ValueError:
        return None
    if not isinstance(error, dict):
        return None
    sent_at = _parse_ts(receipt.get("created_at"))
    failed_at = _parse_ts(receipt.get("updated_at")) or sent_at
    if sent_at is None or failed_at is None:
        return None
    slept = _sleep_covering(failed_at, sleeps or [])
    description = describe_failure(
        error.get("message"),
        code=error.get("code"),
        slept=slept is not None,
        provider=receipt.get("provider"),
        machine=machine,
    )
    words = description["words"]
    if not words:
        return None
    payload = {
        "error": words,
        "failure_class": description["failure_class"],
        "code": description["code"],
        "headline": description["headline"],
        "sentence": description["sentence"],
    }
    if description["failure_class"] == "machine_slept" and slept is not None:
        payload["cut_off_at"] = slept[0].isoformat()
    return sent_at, failed_at, payload, f"{description['headline']}: {words}"


# How far apart a hook's failure report and the transcript's record of the
# same failure can be stamped.
_HOOK_FAILURE_MATCH = timedelta(seconds=30)


def _crashed_run_notice(session, run) -> tuple[datetime, str, dict[str, Any]] | None:
    """(when, run id, api_error payload) for a run whose provider process died, else None."""

    from zerg.services.provider_failure import describe_failure

    if getattr(run, "end_reason", None) != "provider_crashed":
        return None
    ended_at = getattr(run, "ended_at", None)
    crashed_at = ended_at if isinstance(ended_at, datetime) else _parse_ts(ended_at)
    if crashed_at is None:
        return None
    from zerg.generated.provider_brands import provider_display_name

    agent = provider_display_name(getattr(session, "provider", None), fallback="The agent")
    words = f"{agent}'s process ended unexpectedly."
    description = describe_failure(words, code="provider_crashed", provider=getattr(session, "provider", None))
    return (
        crashed_at,
        str(getattr(run, "id", None) or "run"),
        {
            "error": words,
            "failure_class": description["failure_class"],
            "headline": description["headline"],
            "sentence": description["sentence"],
        },
    )


def _notice_key(entry: Mapping[str, Any]) -> tuple[str, str, str]:
    # A Monitor's events share a task id and carry no status: the event text
    # is what tells one copy of an event from a different event.
    return (str(entry["task_id"]), str(entry.get("status") or ""), str(entry.get("event") or ""))


def _event_source_position(event: Mapping[str, Any]) -> int | None:
    locator = event.get("raw_locator")
    pos = locator.get("source_position") if isinstance(locator, Mapping) else None
    return pos if type(pos) is int else None


def _queued_copies_of_delivered_notices(facts: list[dict[str, object]]) -> set[int]:
    """Source positions of Claude queue-operation notices that a user line delivers again.

    Claude writes a background task's notice twice: a ``queue-operation``
    enqueue and, when the turn picks it up, a ``user`` line with the same
    ``<task-notification>``. The user copy is the one shown. A notice absorbed
    mid-turn has no user copy, so its queue copy is the only row and stays.

    The pairing reads the session's facts, not the page, so the queue copy
    stays hidden when a page boundary falls between the two lines. Each user
    copy takes the nearest earlier unpaired queue copy with the same key (the
    enqueue precedes its delivery), else the nearest later one. A Monitor can
    repeat its text, so one user copy hides exactly one queue copy.
    """

    unpaired: dict[tuple[str, str, str], list[tuple[int, int]]] = {}
    queue_entries: dict[int, list[tuple[int, int] | None]] = {}
    deliveries: list[tuple[int, tuple[str, str, str]]] = []
    for fact in facts:
        pos = fact.get("source_position")
        if fact.get("kind") != "delegation.task_notification" or type(pos) is not int:
            continue
        payload = fact.get("payload")
        source = payload.get("source") if isinstance(payload, Mapping) else None
        entries = task_notification_entries(payload)
        if source == "queue_operation":
            slots = queue_entries.setdefault(pos, [])
            for entry in entries:
                if not entry.get("task_id"):
                    slots.append(None)
                    continue
                slot = (pos, len(slots))
                slots.append(slot)
                unpaired.setdefault(_notice_key(entry), []).append(slot)
        elif source in {"user", "user_message"}:
            deliveries.extend((pos, _notice_key(entry)) for entry in entries if entry.get("task_id"))
    if not queue_entries or not deliveries:
        return set()
    for slots in unpaired.values():
        slots.sort()
    paired: set[tuple[int, int]] = set()
    for pos, key in sorted(deliveries):
        candidates = unpaired.get(key)
        if not candidates:
            continue
        index = bisect_left(candidates, (pos, -1))
        paired.add(candidates.pop(index - 1 if index > 0 else index))
    return {pos for pos, slots in queue_entries.items() if slots and all(slot is not None and slot in paired for slot in slots)}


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
    closed_override: bool | None = None,
    api_error_id_prefix: str = "fact:api_error",
    machine_sleeps: list[tuple[datetime, datetime]] | None = None,
) -> tuple[list[dict[str, object]], dict[str, dict[str, object]]]:
    """Project one transcript page into served items, and the turn ends it used."""

    sleeps = machine_sleeps or []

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
    provider = getattr(session, "provider", None)
    machine = _machine_name(session)
    session_run = getattr(getattr(session, "session_state", None), "run", None)
    cursor_run_ended = getattr(session, "provider", None) == "cursor" and getattr(session_run, "lifecycle", None) == "ended"
    is_closed = (
        closed_override
        if closed_override is not None
        else (getattr(getattr(session, "runtime_display", None), "lifecycle", None) == "closed")
    )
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
    if page_is_tail and not is_closed and turn_ends:
        live_agent_count = _live_pending_agent_count(session)
        if live_agent_count > 0:
            # Stamp the tail turn_end when live background agents are still running
            # so Web and iOS both render the turn-end marker as pending instead of
            # "Done" on providers (e.g. Claude Console) whose stop_hook_summary
            # closes the turn without pending_background_agents.
            for event in reversed(events):
                ev_id = str(event["event_id"])
                tail_te = turn_ends.get(ev_id)
                if tail_te is not None:
                    existing_pending = tail_te.get("pending_background_agents")
                    if not (type(existing_pending) is int and existing_pending > 0):
                        turn_ends = {**turn_ends, ev_id: {**tail_te, "pending_background_agents": live_agent_count}}
                    break
    facts_by_pos = _index_facts_by_position(facts)
    attached_api_error_positions: set[int] = set()
    projected_with_ts: list[tuple[datetime, int, dict[str, object]]] = []
    for index, event in enumerate(events):
        projected_item = _event_projection(
            event,
            session_id=session_id,
            closed=is_closed,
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
            machine=machine,
            sleeps=sleeps,
        )
        ev_ts = _parse_ts(event.get("timestamp")) or datetime.fromtimestamp(0, tz=UTC)
        projected_with_ts.append((ev_ts, index, projected_item))

    event_timestamps = [ts for ts, _idx, _item in projected_with_ts if ts is not None]
    if event_timestamps:
        min_ts = min(event_timestamps)
        max_ts = max(event_timestamps)
        transcript_error_times = [
            at
            for fact in facts
            if fact.get("kind") == "step.api_error" and fact.get("source_epoch") != "hook" and (at := _parse_ts(fact.get("at"))) is not None
        ]
        for fact_index, fact in enumerate(facts):
            if fact.get("kind") != "step.api_error":
                continue
            pos = fact.get("source_position")
            fact_at = _parse_ts(fact.get("at"))
            if fact_at is None:
                continue
            if fact.get("source_epoch") == "hook":
                # A failure the provider reported by hook (Claude's StopFailure)
                # that its transcript also holds is shown once, from the transcript.
                if any(abs(at - fact_at) <= _HOOK_FAILURE_MATCH for at in transcript_error_times):
                    continue
                event_id = f"{api_error_id_prefix}:hook:{fact_at.isoformat()}"
            elif type(pos) is not int or pos in attached_api_error_positions:
                continue
            else:
                event_id = f"{api_error_id_prefix}:{pos}"
            if page_is_tail:
                if fact_at < min_ts:
                    continue
            elif fact_at < min_ts or fact_at > max_ts:
                continue
            payload = fact.get("payload")
            if not isinstance(payload, Mapping):
                continue
            projected_with_ts.append(
                (
                    fact_at,
                    len(events) + fact_index,
                    _notice_item(
                        session_id=session_id,
                        event_id=event_id,
                        at=fact_at,
                        content_text=_format_api_error_text(
                            _served_api_error(payload, provider=provider, machine=machine, slept=_sleep_covering(fact_at, sleeps))
                        ),
                        api_error=_served_api_error(payload, provider=provider, machine=machine, slept=_sleep_covering(fact_at, sleeps)),
                    ),
                )
            )
    # The machine slept while this session was working: say so where it
    # happened, so a gap or a cut-off reply has its reason on the page.
    if event_timestamps and sleeps:
        first_ts, last_ts = min(event_timestamps), max(event_timestamps)
        # The session's own work: this page's events and its recent provider
        # facts, so a sleep at a page edge still finds the work before it.
        work_times = [*event_timestamps, *(at for fact in facts if (at := _parse_ts(fact.get("at"))) is not None)]
        for slept_at, woke_at in sleeps:
            if woke_at - slept_at < _SLEEP_MIN_SHOWN:
                continue
            # Once: on the page where the sleep began, on the tail when it began
            # after the newest event, or on the page that opens with what the
            # machine wrote as it woke (the previous page then ended before it).
            if not (
                first_ts <= slept_at <= last_ts
                or (page_is_tail and slept_at > last_ts)
                or slept_at < first_ts <= woke_at + _SLEEP_ERROR_AFTER_WAKE
            ):
                continue
            if not any(slept_at - _SLEEP_RECENT_WORK <= ts <= woke_at for ts in work_times):
                continue
            projected_with_ts.append(
                (
                    slept_at,
                    len(events) + len(facts) + len(receipts) + 1,
                    _sleep_item(session_id=session_id, slept_at=slept_at, woke_at=woke_at, machine=machine),
                )
            )
    # A Console turn whose provider failed without writing the failure into its
    # transcript (Codex's app-server reports it only on the wire) still shows
    # the failure where the person reads the conversation, once.
    if page_is_tail:
        shown_errors = [at for fact in facts if fact.get("kind") == "step.api_error" and (at := _parse_ts(fact.get("at"))) is not None]
        for receipt_index, receipt in enumerate(receipts):
            notice = _failed_turn_notice(receipt, machine=machine, sleeps=sleeps)
            if notice is None:
                continue
            started_at, failed_at, payload, content = notice
            if any(started_at <= at <= failed_at + timedelta(seconds=5) for at in shown_errors):
                continue
            projected_with_ts.append(
                (
                    failed_at,
                    len(events) + len(facts) + receipt_index,
                    _notice_item(
                        session_id=session_id,
                        event_id=f"receipt:{receipt.get('id')}:failure",
                        at=failed_at,
                        content_text=content,
                        api_error=payload,
                    ),
                )
            )
        # A terminal provider whose process died (killed, crashed) wrote nothing
        # about it; the run's end is the record, shown where the person reads.
        crash = _crashed_run_notice(session, session_run)
        if crash is not None and not any(abs(at - crash[0]) <= _HOOK_FAILURE_MATCH for at in shown_errors):
            crashed_at, run_id, payload = crash
            projected_with_ts.append(
                (
                    crashed_at,
                    len(events) + len(facts) + len(receipts),
                    _notice_item(
                        session_id=session_id,
                        event_id=f"run:{run_id}:crash",
                        at=crashed_at,
                        content_text=f"{payload['headline']}: {payload['error']}",
                        api_error=payload,
                    ),
                )
            )
    if len(projected_with_ts) > len(events):
        projected_with_ts.sort(key=lambda entry: (entry[0], entry[1]))
    items = [entry[2] for entry in projected_with_ts]

    hidden_positions = _queued_copies_of_delivered_notices(facts)
    if hidden_positions:
        hidden_ids = {
            str(event["event_id"])
            for event in events
            if event.get("interaction_kind") == "provider_notification" and _event_source_position(event) in hidden_positions
        }
        items = [item for item in items if not (isinstance(item.get("event"), Mapping) and item["event"].get("id") in hidden_ids)]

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
    root_session_id: str | None = None,
    head_session_id: str | None = None,
    path_session_ids: list[str] | None = None,
    transcript_revision_override: int | None = None,
) -> dict[str, object]:
    """The served projection for one page: the shape `/events` and `/projection` return."""

    total = int(page.get("total") or 0) if page is not None else 0
    event_item_count = sum(1 for item in items if item.get("kind") == "event")
    return {
        "root_session_id": root_session_id or str(session_id),
        "focus_session_id": str(session_id),
        "head_session_id": head_session_id or str(session_id),
        "path_session_ids": path_session_ids or [str(session_id)],
        "items": items,
        "total": total,
        "page_offset": (max(0, total - event_item_count) if anchor == "tail" and cursor is None else 0),
        "branch_mode": branch_mode,
        "abandoned_events": int(page.get("abandoned_events") or 0) if page is not None else 0,
        "generation_id": page.get("generation_id") if page is not None else None,
        "next_cursor": page.get("next_cursor") if page is not None else None,
        "has_more": page.get("has_more") is True if page is not None else False,
        "transcript_revision": (transcript_revision_override if transcript_revision_override is not None else transcript_revision(session)),
    }


_CLONING_NATIVE_FORK_PROVIDERS = frozenset({"claude", "codex"})
_MAX_FORWARD_CLONE_SKIP_BATCHES = 25


@dataclass
class _SegmentContext:
    session_id: UUID
    session: Any
    session_commit_seq: str
    storage: dict[str, object] | None
    storage_result: dict[str, object] | None
    receipts: list[dict[str, object]]
    facts: list[dict[str, object]]
    media_refs: list[dict[str, object]]
    is_cloning_native_fork: bool


def _continuation_path_info(session: Any, focus_session_id: UUID) -> tuple[list[UUID], set[str]]:
    lineage = getattr(session, "_continuation_lineage", None)
    if not isinstance(lineage, Mapping):
        return [focus_session_id], set()
    raw_path = lineage.get("path_session_ids")
    if not isinstance(raw_path, list) or len(raw_path) <= 1:
        return [focus_session_id], set()
    parsed: list[UUID] = []
    seen: set[UUID] = set()
    for raw_sid in raw_path:
        try:
            uid = UUID(str(raw_sid))
        except ValueError:
            continue
        if uid not in seen:
            seen.add(uid)
            parsed.append(uid)
    if not parsed or parsed[-1] != focus_session_id:
        if focus_session_id in seen:
            parsed = [uid for uid in parsed if uid != focus_session_id]
        parsed.append(focus_session_id)
    forked_ids = {str(x) for x in (lineage.get("forked_session_ids") or []) if x}
    return parsed, forked_ids


# Home labels that describe a place, not a machine (web SessionDetailPage keeps the same set).
_GENERIC_HOME_LABELS = frozenset({"On this Mac", "Hosted", "Moved to cloud", "This machine"})


def _machine_name(session: Any) -> str | None:
    """The machine a session runs on, as its header names it, or None when no machine was recorded."""

    # The recorded device first: it is the identity the machine's sleeps are read by.
    control = getattr(session, "control", None)
    for candidate in (
        getattr(session, "device_id", None),
        getattr(control, "device_id", None) if control is not None else None,
        getattr(session, "home_label", None),
    ):
        text = str(candidate or "").strip()
        if text and text not in _GENERIC_HOME_LABELS:
            return text
    return None


def _segment_machine_label(session: Any) -> str:
    caps = getattr(session, "capabilities", None)
    for candidate in (
        getattr(caps, "target_machine_name", None) if caps is not None else None,
        getattr(session, "home_label", None),
        getattr(session, "device_id", None),
        getattr(session, "origin_label", None),
        getattr(session, "environment", None),
    ):
        text = str(candidate or "").strip()
        if text:
            return text
    return "Local"


def _seam_projection_item(prev_seg: _SegmentContext, curr_seg: _SegmentContext) -> dict[str, object]:
    started_at = getattr(curr_seg.session, "started_at", None)
    ts = started_at.isoformat() if isinstance(started_at, datetime) else datetime.now(UTC).isoformat()
    return {
        "kind": "seam",
        "session_id": str(curr_seg.session_id),
        "timestamp": ts,
        "event": None,
        "action": None,
        "continued_from_session_id": str(prev_seg.session_id),
        "continuation_kind": "continuation",
        "origin_label": _segment_machine_label(curr_seg.session),
        "parent_origin_label": _segment_machine_label(prev_seg.session),
        "parent_continuation_kind": getattr(prev_seg.session, "continuation_kind", None),
        "branched_from_event_id": None,
    }


def _first_receipt_cut_info(seg: _SegmentContext) -> tuple[str | None, datetime | None]:
    if not seg.is_cloning_native_fork:
        return None, None
    receipts_sorted = sorted(
        seg.receipts,
        key=lambda r: _parse_ts(r.get("created_at")) or datetime.max.replace(tzinfo=UTC),
    )
    first_event_id: str | None = None
    first_receipt_at: datetime | None = None
    for receipt in receipts_sorted:
        if first_receipt_at is None:
            first_receipt_at = _parse_ts(receipt.get("created_at"))
        ev_id = receipt.get("event_id")
        if isinstance(ev_id, str) and ev_id.strip():
            first_event_id = ev_id.strip()
            break
    started_at = _parse_ts(getattr(seg.session, "started_at", None))
    cut_ts = started_at or first_receipt_at
    return first_event_id, cut_ts


def _cut_cloning_events(
    events: list[dict[str, object]],
    *,
    first_receipt_event_id: str | None,
    cut_ts: datetime | None,
) -> tuple[list[dict[str, object]], bool]:
    """Trim cloned parent prefix events from a Claude/Codex native-fork child slice.

    Returns ``(kept_events, reached_cut_boundary)``.
    """

    if not events:
        return [], True
    if first_receipt_event_id:
        for idx, ev in enumerate(events):
            if str(ev.get("event_id") or "") == first_receipt_event_id:
                return events[idx:], True
        # Receipt event is not in this slice: either every event here is strictly
        # older than the child session (cloned parent prefix), or every event is
        # strictly newer than the first receipt.
        if cut_ts is not None:
            newest_ts = _parse_ts(events[-1].get("timestamp"))
            if newest_ts is not None and newest_ts < cut_ts - timedelta(seconds=10):
                return [], True
        return events, False

    # Fallback when Turn 1 receipt has not linked a durable_event_id yet.
    for idx, ev in enumerate(events):
        text = str(ev.get("content_text") or "")
        if "<longhouse_continuation_context>" in text:
            return events[idx:], True
        ev_ts = _parse_ts(ev.get("timestamp"))
        if cut_ts is not None and ev_ts is not None and ev_ts >= cut_ts:
            return events[idx:], idx > 0
    return [], True


def _segment_estimated_total(seg: _SegmentContext) -> int:
    if seg.storage is None:
        return 0
    st = seg.storage.get("session")
    if isinstance(st, Mapping):
        u = int(st.get("user_messages") or 0)
        a = int(st.get("assistant_messages") or 0)
        t = int(st.get("tool_calls") or 0)
        if u + a + t > 0:
            return u + a + t
    return int(getattr(seg.session, "user_messages", 0) or 0) + int(getattr(seg.session, "assistant_messages", 0) or 0)


def _aggregate_thread_counts(segments: list[_SegmentContext]) -> tuple[int, int, int]:
    """Sum user/assistant/tool counts across stitched segments without double-counting cloned native forks."""

    user_total = 0
    assistant_total = 0
    tool_total = 0
    for seg in segments:
        u = int(getattr(seg.session, "user_messages", 0) or 0)
        a = int(getattr(seg.session, "assistant_messages", 0) or 0)
        t = int(getattr(seg.session, "tool_calls", 0) or 0)
        if seg.is_cloning_native_fork:
            user_total = max(user_total, u)
            assistant_total = max(assistant_total, a)
            tool_total = max(tool_total, t)
        else:
            user_total += u
            assistant_total += a
            tool_total += t
    return user_total, assistant_total, tool_total


async def _resolve_segment_chain(
    catalogd,
    *,
    focus_session_id: UUID,
    focus_session: Any,
    focus_commit_seq: str,
    focus_storage: dict[str, object] | None,
    focus_storage_result: dict[str, object] | None,
    owner_id: int,
    timing: ServerTimingRecorder,
    with_page: bool,
) -> list[_SegmentContext]:
    path_uuids, forked_ids = _continuation_path_info(focus_session, focus_session_id)
    if len(path_uuids) <= 1:
        receipts, facts = await _session_provenance(catalogd, focus_session_id, focus_storage)
        media_refs = (
            focus_storage_result.get("media_refs")
            if focus_storage is not None and focus_storage_result is not None and isinstance(focus_storage_result.get("media_refs"), list)
            else []
        )
        return [
            _SegmentContext(
                session_id=focus_session_id,
                session=focus_session,
                session_commit_seq=focus_commit_seq,
                storage=focus_storage,
                storage_result=focus_storage_result,
                receipts=receipts,
                facts=facts,
                media_refs=media_refs,
                is_cloning_native_fork=False,
            )
        ]

    ancestor_ids = path_uuids[:-1]

    async def _safe_resolve(uid: UUID):
        try:
            return await _resolve_storage_v2_session(catalogd, uid, owner_id=owner_id, timing=timing, with_page=with_page)
        except HTTPException:
            return None

    ancestor_resolved = await asyncio.gather(*(_safe_resolve(uid) for uid in ancestor_ids))
    raw_entries: list[tuple[UUID, Any, str, dict[str, object] | None, dict[str, object] | None]] = []
    for res in ancestor_resolved:
        if res is not None:
            raw_entries.append(res)
    raw_entries.append((focus_session_id, focus_session, focus_commit_seq, focus_storage, focus_storage_result))

    provenance_list = await asyncio.gather(*(_session_provenance(catalogd, entry[0], entry[3]) for entry in raw_entries))
    segments: list[_SegmentContext] = []
    for idx, ((sid, sess, seq, stor, stor_res), (rec, fct)) in enumerate(zip(raw_entries, provenance_list, strict=True)):
        media = (
            stor_res.get("media_refs") if stor is not None and stor_res is not None and isinstance(stor_res.get("media_refs"), list) else []
        )
        is_cloning = (
            idx > 0
            and str(getattr(sess, "provider", "") or "").strip().lower() in _CLONING_NATIVE_FORK_PROVIDERS
            and str(sid) in forked_ids
        )
        segments.append(
            _SegmentContext(
                session_id=sid,
                session=sess,
                session_commit_seq=seq,
                storage=stor,
                storage_result=stor_res,
                receipts=rec,
                facts=fct,
                media_refs=media,
                is_cloning_native_fork=is_cloning,
            )
        )
    return segments


async def _stitch_projection_page(
    segments: list[_SegmentContext],
    *,
    owner_id: int,
    branch_mode: str,
    limit: int,
    cursor: str | None,
    anchor: str,
    timing: ServerTimingRecorder,
) -> tuple[list[dict[str, object]], dict[str, object], dict[str, dict[str, object]], list[dict[str, object]]]:
    """Read and stitch one paginated slice across `[S_0 .. S_focus]` with deterministic seams."""

    total_segments = len(segments)
    seg_index_by_id = {seg.session_id: idx for idx, seg in enumerate(segments)}
    cut_info_by_idx = {idx: _first_receipt_cut_info(seg) for idx, seg in enumerate(segments)}

    if cursor is not None:
        try:
            decoded = decode_render_detail_cursor_token(cursor)
        except ValueError as exc:
            raise HTTPException(status_code=status.HTTP_422_UNPROCESSABLE_ENTITY, detail="Invalid event cursor.") from exc
        if decoded.session_id not in seg_index_by_id:
            raise HTTPException(status_code=status.HTTP_422_UNPROCESSABLE_ENTITY, detail="Cursor belongs to a different session.")
        start_idx = seg_index_by_id[decoded.session_id]
    else:
        start_idx = total_segments - 1 if anchor == "tail" else 0

    # Each segment shows the sleeps of the machine it ran on.
    starts_by_device: dict[str, datetime] = {}
    for seg in segments:
        device_id = getattr(seg.session, "device_id", None)
        started_at = getattr(seg.session, "started_at", None)
        if device_id and isinstance(started_at, datetime):
            prior = starts_by_device.get(device_id)
            starts_by_device[device_id] = started_at if prior is None or _aware(started_at) < _aware(prior) else prior
    catalogd = get_catalogd_client()
    sleep_lists = await asyncio.gather(
        *(_machine_sleeps(catalogd, owner_id=owner_id, device_id=device_id, since=since) for device_id, since in starts_by_device.items())
    )
    sleeps_by_device = dict(zip(starts_by_device, sleep_lists, strict=True))

    focus_turn_ends: dict[str, dict[str, object]] = {}
    focus_events: list[dict[str, object]] = []
    focus_generation_id: str | None = None
    total_by_seg: dict[int, int] = {}
    abandoned_by_seg: dict[int, int] = {}
    latest_event_id: str | None = None

    def _project_seg(idx: int, seg_events: list[dict[str, object]], *, seg_cursor: str | None, seg_total: int, seg_has_more: bool):
        nonlocal focus_turn_ends
        seg = segments[idx]
        seg_page_obj = {"events": seg_events, "total": seg_total, "has_more": seg_has_more}
        projected, turn_ends = _page_items(
            owner_id=owner_id,
            session_id=seg.session_id,
            session=seg.session,
            anchor=anchor,
            cursor=seg_cursor,
            page=seg_page_obj,
            receipts=seg.receipts,
            facts=seg.facts,
            media_refs=seg.media_refs,
            closed_override=True if idx < total_segments - 1 else None,
            api_error_id_prefix=f"fact:{seg.session_id}:api_error",
            machine_sleeps=sleeps_by_device.get(getattr(seg.session, "device_id", None) or ""),
        )
        if idx == total_segments - 1:
            focus_turn_ends = turn_ends
        return projected

    next_cursor: str | None = None
    has_more = False

    if anchor == "tail":
        blocks_reversed: list[list[dict[str, object]]] = []
        remaining = limit
        cur_cursor = cursor
        idx = start_idx
        while idx >= 0 and remaining > 0:
            seg = segments[idx]
            if seg.storage is None:
                kept_events: list[dict[str, object]] = []
                reached_start = True
                seg_total = 0
                seg_has_more = False
            else:
                seg_page = await read_storage_v2_session_events_page(
                    session_id=seg.session_id,
                    owner_id=str(owner_id),
                    cursor=cur_cursor,
                    anchor="tail",
                    limit=remaining,
                    branch_mode=branch_mode,
                    timing=timing,
                )
                raw_events = list(seg_page.get("events") or [])
                seg_total = int(seg_page.get("total") or 0)
                total_by_seg[idx] = seg_total
                abandoned_by_seg[idx] = int(seg_page.get("abandoned_events") or 0)
                if idx == total_segments - 1:
                    focus_generation_id = seg_page.get("generation_id")  # type: ignore[assignment]
                if seg.is_cloning_native_fork:
                    first_ev_id, cut_ts = cut_info_by_idx[idx]
                    kept_events, hit_cut = _cut_cloning_events(raw_events, first_receipt_event_id=first_ev_id, cut_ts=cut_ts)
                    reached_start = hit_cut or not bool(seg_page.get("has_more"))
                else:
                    kept_events = raw_events
                    reached_start = not bool(seg_page.get("has_more"))
                seg_has_more = not reached_start

            if kept_events:
                if idx == total_segments - 1:
                    focus_events = kept_events
                if latest_event_id is None:
                    latest_event_id = str(kept_events[-1]["event_id"])
                blocks_reversed.append(
                    _project_seg(idx, kept_events, seg_cursor=cur_cursor, seg_total=seg_total, seg_has_more=seg_has_more)
                )
                remaining -= len(kept_events)

            if not reached_start:
                has_more = True
                next_cursor = str(kept_events[0]["cursor"]) if kept_events else None
                break

            # We reached the start of this segment's authored events.
            if idx > 0:
                # If cur_cursor was set and yielded 0 authored events, the prior
                # page already emitted the seam immediately above that cursor.
                if cur_cursor is None or len(kept_events) > 0:
                    blocks_reversed.append([_seam_projection_item(segments[idx - 1], seg)])
                if remaining <= 0:
                    earlier_has_data = any(segments[j].storage is not None for j in range(idx))
                    if earlier_has_data and kept_events:
                        has_more = True
                        next_cursor = str(kept_events[0]["cursor"])
                    break
                idx -= 1
                cur_cursor = None
            else:
                has_more = False
                next_cursor = None
                break

        blocks_reversed.reverse()
        items = [item for block in blocks_reversed for item in block]
    else:
        items = []
        remaining = limit
        cur_cursor = cursor
        idx = start_idx
        while idx < total_segments and remaining > 0:
            seg = segments[idx]
            if idx > start_idx:
                items.append(_seam_projection_item(segments[idx - 1], seg))

            if seg.storage is None:
                kept_events = []
                reached_end = True
                seg_total = 0
                seg_has_more = False
            elif seg.is_cloning_native_fork and cur_cursor is None:
                first_ev_id, cut_ts = cut_info_by_idx[idx]
                kept_events = []
                reached_end = True
                seg_total = 0
                seg_has_more = False
                scan_cursor: str | None = None
                passed_cut = False
                batch_limit = max(remaining, 100)
                for _ in range(_MAX_FORWARD_CLONE_SKIP_BATCHES):
                    seg_page = await read_storage_v2_session_events_page(
                        session_id=seg.session_id,
                        owner_id=str(owner_id),
                        cursor=scan_cursor,
                        anchor="start",
                        limit=batch_limit if not passed_cut else max(1, remaining - len(kept_events)),
                        branch_mode=branch_mode,
                        timing=timing,
                    )
                    seg_total = int(seg_page.get("total") or 0)
                    total_by_seg[idx] = seg_total
                    abandoned_by_seg[idx] = int(seg_page.get("abandoned_events") or 0)
                    if idx == total_segments - 1:
                        focus_generation_id = seg_page.get("generation_id")  # type: ignore[assignment]
                    raw_events = list(seg_page.get("events") or [])
                    page_has_more = bool(seg_page.get("has_more"))
                    if not passed_cut:
                        # Look for the first authored event in this forward batch.
                        cut_idx: int | None = None
                        if first_ev_id:
                            for i_ev, ev in enumerate(raw_events):
                                if str(ev.get("event_id") or "") == first_ev_id:
                                    cut_idx = i_ev
                                    break
                        else:
                            for i_ev, ev in enumerate(raw_events):
                                text = str(ev.get("content_text") or "")
                                ev_ts = _parse_ts(ev.get("timestamp"))
                                if "<longhouse_continuation_context>" in text or (
                                    cut_ts is not None and ev_ts is not None and ev_ts >= cut_ts
                                ):
                                    cut_idx = i_ev
                                    break
                        if cut_idx is not None:
                            passed_cut = True
                            authored = raw_events[cut_idx:]
                            if len(authored) > remaining:
                                kept_events.extend(authored[:remaining])
                                reached_end = False
                                seg_has_more = True
                                break
                            kept_events.extend(authored)
                            if not page_has_more:
                                reached_end = True
                                seg_has_more = False
                                break
                            if len(kept_events) >= remaining:
                                reached_end = False
                                seg_has_more = True
                                break
                        elif not page_has_more:
                            reached_end = True
                            seg_has_more = False
                            break
                    else:
                        take = remaining - len(kept_events)
                        if len(raw_events) > take:
                            kept_events.extend(raw_events[:take])
                            reached_end = False
                            seg_has_more = True
                            break
                        kept_events.extend(raw_events)
                        if not page_has_more:
                            reached_end = True
                            seg_has_more = False
                            break
                        if len(kept_events) >= remaining:
                            reached_end = False
                            seg_has_more = True
                            break
                    next_scan = seg_page.get("next_cursor")
                    if not next_scan or next_scan == scan_cursor:
                        reached_end = True
                        seg_has_more = False
                        break
                    scan_cursor = str(next_scan)
            else:
                seg_page = await read_storage_v2_session_events_page(
                    session_id=seg.session_id,
                    owner_id=str(owner_id),
                    cursor=cur_cursor,
                    anchor="start",
                    limit=remaining,
                    branch_mode=branch_mode,
                    timing=timing,
                )
                kept_events = list(seg_page.get("events") or [])
                seg_total = int(seg_page.get("total") or 0)
                total_by_seg[idx] = seg_total
                abandoned_by_seg[idx] = int(seg_page.get("abandoned_events") or 0)
                if idx == total_segments - 1:
                    focus_generation_id = seg_page.get("generation_id")  # type: ignore[assignment]
                reached_end = not bool(seg_page.get("has_more"))
                seg_has_more = not reached_end

            if kept_events:
                if idx == total_segments - 1:
                    focus_events = kept_events
                latest_event_id = str(kept_events[-1]["event_id"])
                items.extend(_project_seg(idx, kept_events, seg_cursor=cur_cursor, seg_total=seg_total, seg_has_more=seg_has_more))
                remaining -= len(kept_events)

            if not reached_end:
                has_more = True
                next_cursor = str(kept_events[-1]["cursor"]) if kept_events else None
                break

            if idx + 1 < total_segments:
                later_has_data = any(segments[j].storage is not None for j in range(idx + 1, total_segments))
                if remaining <= 0:
                    if later_has_data and kept_events:
                        has_more = True
                        next_cursor = str(kept_events[-1]["cursor"])
                    elif not later_has_data:
                        # Trailing empty control-only head segment(s): attach
                        # their seam(s) now so the forward stream finishes cleanly.
                        for j in range(idx + 1, total_segments):
                            items.append(_seam_projection_item(segments[j - 1], segments[j]))
                        has_more = False
                        next_cursor = None
                    break
                idx += 1
                cur_cursor = None
            else:
                has_more = False
                next_cursor = None
                break

    # Compute combined total across all segments without double-counting cloned forks.
    stitched_total = 0
    for idx, seg in enumerate(segments):
        seg_count = total_by_seg.get(idx, _segment_estimated_total(seg))
        if seg.is_cloning_native_fork:
            stitched_total = max(stitched_total, seg_count)
        else:
            stitched_total += seg_count
    event_items_len = sum(1 for item in items if item.get("kind") == "event")
    stitched_total = max(stitched_total, event_items_len)

    page_meta: dict[str, object] = {
        "events": focus_events,
        "total": stitched_total,
        "abandoned_events": sum(abandoned_by_seg.values()),
        "generation_id": focus_generation_id,
        "next_cursor": next_cursor,
        "has_more": has_more,
        "latest_event_id": latest_event_id,
    }
    return items, page_meta, focus_turn_ends, focus_events


def _stitched_workspace_envelope(
    *,
    owner_id: int,
    session_id: UUID,
    segments: list[_SegmentContext],
    branch_mode: str,
    anchor: str,
    cursor: str | None,
    items: list[dict[str, object]],
    page_meta: dict[str, object] | None,
    focus_turn_ends: dict[str, dict[str, object]],
    focus_events: list[dict[str, object]],
    sync_warning: dict[str, object] | None,
) -> dict[str, object]:
    focus_seg = segments[-1]
    session = focus_seg.session
    storage = focus_seg.storage
    facts = focus_seg.facts
    receipts = focus_seg.receipts
    control_only = all(seg.storage is None for seg in segments)
    latest_event_id = (
        str(page_meta.get("latest_event_id"))
        if isinstance(page_meta, Mapping) and page_meta.get("latest_event_id")
        else (str(focus_events[-1]["event_id"]) if focus_events else None)
    )
    fingerprint_payload = {
        "session_commit_seq": focus_seg.session_commit_seq,
        "segment_storage_seqs": [seg.storage.get("commit_seq") if seg.storage is not None else None for seg in segments],
        "control_only": control_only,
        "generation_id": page_meta.get("generation_id") if page_meta is not None else None,
        "latest_event_id": latest_event_id,
        "next_cursor": page_meta.get("next_cursor") if page_meta is not None else None,
        "path_session_ids": [str(seg.session_id) for seg in segments],
    }
    fingerprint = hashlib.sha256(json.dumps(fingerprint_payload, sort_keys=True, separators=(",", ":")).encode()).hexdigest()

    user_total, assistant_total, tool_total = _aggregate_thread_counts(segments)
    session_json = session.model_dump(mode="json")
    session_json["user_messages"] = user_total
    session_json["assistant_messages"] = assistant_total
    session_json["tool_calls"] = tool_total
    session_json["input_receipts"] = served_input_receipts(receipts)
    session_json["last_turn"] = last_turn(facts, focus_turn_ends)
    session_json["recap"] = recap(facts)
    session_json["goal"] = project_goal(facts)
    session_json["sync_warning"] = sync_warning
    session_state_obj = getattr(session, "session_state", None)
    last_user_ts = latest_user_turn_at(
        getattr(session_state_obj, "last_user_input_at", None),
        getattr(getattr(session_state_obj, "turn", None), "started_at", None),
    )
    for event in reversed(focus_events):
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

    thread_sessions = [(session_json if seg.session_id == session_id else seg.session.model_dump(mode="json")) for seg in segments]
    root_sid = str(segments[0].session_id)
    head_sid = str(getattr(session, "thread_head_session_id", None) or session_id)
    path_sids = [str(seg.session_id) for seg in segments]
    stitched_rev = sum(transcript_revision(seg.session) for seg in segments)
    storage_session = storage.get("session") if storage is not None else None
    return {
        "session": session_json,
        "transcript_revision": stitched_rev,
        "thread": {
            "root_session_id": root_sid,
            "head_session_id": head_sid,
            "sessions": thread_sessions,
        },
        "projection": _projection(
            session_id=session_id,
            session=session,
            branch_mode=branch_mode,
            anchor=anchor,
            cursor=cursor,
            page=page_meta,
            items=items,
            root_session_id=root_sid,
            head_session_id=head_sid,
            path_session_ids=path_sids,
            transcript_revision_override=stitched_rev,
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
            "thread_session_count": len(segments),
            "fingerprint": fingerprint,
        },
        "control_only": control_only,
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


def _shell_run_failed(session) -> bool:
    """Whether the session's run ended because its provider failed (crashed, signed out, ...)."""

    run = getattr(getattr(session, "session_state", None), "run", None)
    return getattr(run, "ended_at", None) is not None and run_end_is_failure(getattr(run, "end_reason", None))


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
            # Nothing durable yet: serve the shell while it can be driven, or
            # when its provider failed before writing anything, so the failure
            # has somewhere to show.
            if not (
                getattr(session, "origin_kind", None) == "console"
                or session.capabilities.live_control_available
                or session.capabilities.can_start_turn
                or _shell_run_failed(session)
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


# Sleeps closer together than this (a dark wake of a few seconds) read as one.
_SLEEP_MERGE_GAP = timedelta(seconds=60)
# A sleep shorter than this is not worth a row.
_SLEEP_MIN_SHOWN = timedelta(seconds=60)
# A sleep is shown in a session that did something this long before it.
_SLEEP_RECENT_WORK = timedelta(minutes=15)
# A provider error this close after a wake happened because of the sleep.
_SLEEP_ERROR_AFTER_WAKE = timedelta(seconds=120)


async def _machine_sleeps(catalogd, *, owner_id: int, device_id: str | None, since: object) -> list[tuple[datetime, datetime]]:
    """The machine's sleeps since the session started, merged across short dark wakes, oldest first."""

    if catalogd is None or not device_id or not isinstance(since, datetime):
        return []
    try:
        result = await catalogd.call(
            "machine.sleeps.read.v2",
            {"owner_id": owner_id, "device_id": device_id, "since": _aware(since).isoformat(), "limit": 200},
            timeout_seconds=1.0,
        )
    except Exception:  # noqa: BLE001 - a page without sleeps still renders
        logger.warning("Failed to read machine sleeps for %s", device_id, exc_info=True)
        return []
    rows = result.get("sleeps") if isinstance(result, dict) else None
    intervals = sorted(
        (slept, woke)
        for row in (rows if isinstance(rows, list) else [])
        if isinstance(row, dict)
        and (slept := _parse_ts(row.get("slept_at"))) is not None
        and (woke := _parse_ts(row.get("woke_at"))) is not None
        and woke > slept
    )
    merged: list[tuple[datetime, datetime]] = []
    for slept, woke in intervals:
        if merged and slept - merged[-1][1] <= _SLEEP_MERGE_GAP:
            merged[-1] = (merged[-1][0], max(merged[-1][1], woke))
        else:
            merged.append((slept, woke))
    return merged


def _sleep_covering(at: datetime | None, sleeps: list[tuple[datetime, datetime]]) -> tuple[datetime, datetime] | None:
    """The sleep a provider error at ``at`` belongs to: written during it or just after the wake."""

    if at is None:
        return None
    return next((sleep for sleep in sleeps if sleep[0] <= at <= sleep[1] + _SLEEP_ERROR_AFTER_WAKE), None)


def _aware(value: datetime) -> datetime:
    return value if value.tzinfo is not None else value.replace(tzinfo=UTC)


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
    path_uuids, _ = _continuation_path_info(session, session_id)

    if len(path_uuids) > 1:
        segments, sync_warning = await asyncio.gather(
            _resolve_segment_chain(
                catalogd,
                focus_session_id=session_id,
                focus_session=session,
                focus_commit_seq=session_commit_seq,
                focus_storage=storage,
                focus_storage_result=storage_result,
                owner_id=owner_id,
                timing=timing,
                with_page=include_projection,
            ),
            asyncio.to_thread(_session_sync_warning, owner_id=owner_id, device_id=getattr(session, "device_id", None)),
        )
        if len(segments) > 1:
            if include_projection:
                items, page_meta, focus_turn_ends, focus_events = await _stitch_projection_page(
                    segments,
                    owner_id=owner_id,
                    branch_mode=branch_mode,
                    limit=limit,
                    cursor=cursor,
                    anchor=anchor,
                    timing=timing,
                )
            else:
                items, page_meta, focus_turn_ends, focus_events = [], None, {}, []
            envelope = _stitched_workspace_envelope(
                owner_id=owner_id,
                session_id=session_id,
                segments=segments,
                branch_mode=branch_mode,
                anchor=anchor,
                cursor=cursor,
                items=items,
                page_meta=page_meta,
                focus_turn_ends=focus_turn_ends,
                focus_events=focus_events,
                sync_warning=sync_warning,
            )
            fidelity_canary.observe_workspace(envelope)
            return envelope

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

    page, (receipts, facts), sync_warning, machine_sleeps = await asyncio.gather(
        _maybe_read_page(),
        _session_provenance(catalogd, session_id, storage),
        asyncio.to_thread(_session_sync_warning, owner_id=owner_id, device_id=getattr(session, "device_id", None)),
        _machine_sleeps(
            catalogd if include_projection else None,
            owner_id=owner_id,
            device_id=getattr(session, "device_id", None),
            since=getattr(session, "started_at", None),
        ),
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
        machine_sleeps=machine_sleeps,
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
    session_id, session, session_commit_seq, storage, storage_result = resolved
    path_uuids, _ = _continuation_path_info(session, session_id)
    if len(path_uuids) > 1:
        segments = await _resolve_segment_chain(
            catalogd,
            focus_session_id=session_id,
            focus_session=session,
            focus_commit_seq=session_commit_seq,
            focus_storage=storage,
            focus_storage_result=storage_result,
            owner_id=owner_id,
            timing=timing,
            with_page=True,
        )
        if len(segments) > 1:
            items, page_meta, _turn_ends, _events = await _stitch_projection_page(
                segments,
                owner_id=owner_id,
                branch_mode=branch_mode,
                limit=limit,
                cursor=cursor,
                anchor=anchor,
                timing=timing,
            )
            return _projection(
                session_id=session_id,
                session=session,
                branch_mode=branch_mode,
                anchor=anchor,
                cursor=cursor,
                page=page_meta,
                items=items,
                root_session_id=str(segments[0].session_id),
                head_session_id=str(getattr(session, "thread_head_session_id", None) or session_id),
                path_session_ids=[str(seg.session_id) for seg in segments],
                transcript_revision_override=sum(transcript_revision(seg.session) for seg in segments),
            )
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
    (receipts, facts), machine_sleeps = await asyncio.gather(
        _session_provenance(catalogd, session_id, storage),
        _machine_sleeps(
            catalogd,
            owner_id=owner_id,
            device_id=getattr(session, "device_id", None),
            since=getattr(session, "started_at", None),
        ),
    )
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
        machine_sleeps=machine_sleeps,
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
    path_uuids, _ = _continuation_path_info(session, session_id)
    authorized_session_ids = set(path_uuids) | {session_id}

    async def read_one(token: str) -> dict[str, object] | None:
        try:
            decoded = decode_render_detail_cursor_token(token)
        except ValueError as exc:
            raise HTTPException(status_code=status.HTTP_422_UNPROCESSABLE_ENTITY, detail="Invalid event cursor.") from exc
        if decoded.session_id not in authorized_session_ids:
            raise HTTPException(status_code=status.HTTP_422_UNPROCESSABLE_ENTITY, detail="Cursor belongs to a different session.")
        if decoded.event_subordinal >= (1 << 32) - 1:
            return None
        bound = render_detail_cursor_token(replace(decoded, event_subordinal=decoded.event_subordinal + 1))
        try:
            page = await read_storage_v2_session_events_page(
                session_id=decoded.session_id,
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
            "content_text": served_user_text(event, None)[0],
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
