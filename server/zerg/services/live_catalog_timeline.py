"""Timeline list projection served entirely from the bounded live catalog."""

from __future__ import annotations

import asyncio
import json
import logging
import threading
import time
from collections import OrderedDict
from collections.abc import Mapping
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from functools import cached_property
from hashlib import blake2b
from time import monotonic
from typing import Any
from uuid import UUID

from zerg.metrics import shadow_fact_head_limit_exceeded_total
from zerg.models.live_store import LiveLaunchReadiness
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveTimelineCard
from zerg.provider_contract.managed_provider_contracts import contract_for_provider
from zerg.provider_contract.session_title import resolve_timeline_title
from zerg.provider_contract.session_title import resolve_title_provenance
from zerg.provider_contract.session_title import sanitize_timeline_title
from zerg.services.agent_heartbeat_health import DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS
from zerg.services.agents.kernel_capabilities import KernelSessionCapabilities
from zerg.services.agents.kernel_capabilities import project_capabilities_from_rows
from zerg.services.agents.kernel_capabilities import project_console_turn_capabilities
from zerg.services.catalog_facts import decode_catalog_datetime
from zerg.services.catalog_facts import hydrate_catalog_row
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.catalog_read_gateway import canonical_timeline_snapshot
from zerg.services.catalog_read_gateway import shadow_session_state_snapshot
from zerg.services.catalog_read_gateway import shadow_session_states_snapshot
from zerg.services.console_control_projection import project_console_control
from zerg.services.helm_ownership import CONSOLE_RUN_LAUNCH_ORIGIN
from zerg.services.helm_ownership import is_active_helm_connection
from zerg.services.helm_ownership import session_has_active_helm_ownership
from zerg.services.live_launch_readiness import LiveLaunchReadinessView
from zerg.services.live_launch_readiness import project_live_launch_readiness
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.served_state_log import record_served_state
from zerg.services.session_provider_facts import checklist as project_checklist
from zerg.services.session_provider_facts import goal as project_goal
from zerg.services.session_provider_facts import last_turn as project_last_turn
from zerg.services.session_provider_facts import latest_user_turn_at
from zerg.services.session_provider_facts import project_session_hud
from zerg.services.session_provider_facts import provider_facts_from_rows
from zerg.services.session_provider_facts import recap as project_recap
from zerg.services.session_pubsub import TOPIC_TIMELINE
from zerg.services.session_pubsub import get_pubsub
from zerg.services.session_runtime_display import TRANSCRIPT_SYNC_DISPLAY_WINDOW
from zerg.services.session_state_contract import SessionHostFacts
from zerg.services.session_state_contract import project_pending_interaction_facts
from zerg.services.session_state_contract import project_transcript_facts
from zerg.services.session_state_facts_projector import project_served_session_state_facts
from zerg.services.session_views import SessionResponse
from zerg.services.session_views import SessionsListResponse
from zerg.services.session_views import build_compat_runtime_display_response
from zerg.services.session_views import build_live_launch_placeholder_response
from zerg.services.session_views import build_session_capabilities_response
from zerg.services.session_views import build_session_timeline_card_response
from zerg.services.session_views import project_compat_capabilities_from_state
from zerg.services.timeline_read_hub import shared_reads
from zerg.services.timeline_session_listing import TimelineSessionCardResponse
from zerg.services.timeline_session_listing import TimelineSessionListParams
from zerg.services.timeline_session_listing import TimelineSessionsListResponse
from zerg.speed.ledger import earliest_publish
from zerg.speed.ledger import observe_push
from zerg.utils.time import normalize_utc

logger = logging.getLogger(__name__)


def _primary_thread_facts(catalog_facts: Mapping[str, Any]) -> Mapping[str, Any]:
    thread = catalog_facts.get("primary_thread")
    return thread if isinstance(thread, Mapping) else {}


def _thread_config_str(thread: Any, key: str) -> str | None:
    """One string from the thread's provider configuration, or None."""

    if thread is None:
        return None
    provider_config_json = (
        thread.get("provider_config_json") if isinstance(thread, Mapping) else getattr(thread, "provider_config_json", None)
    )
    try:
        config = json.loads(str(provider_config_json or "{}"))
    except (TypeError, ValueError):
        return None
    value = config.get(key) if isinstance(config, dict) else None
    return value.strip() or None if isinstance(value, str) else None


def _thread_config_is_authoritative(thread: Any) -> bool:
    """Return True when ``provider_config_json`` is at least as recent as the latest turn.

    Explicit config updates (``PATCH /config`` or modern Console turn enqueue)
    stamp ``config_updated_at`` on the thread. Legacy pre-sticky-config threads
    have ``config_updated_at = None``, so we still reconcile them from the
    latest Console turn row.
    """
    if thread is None:
        return False
    config_at = decode_catalog_datetime(
        thread.get("config_updated_at") if isinstance(thread, Mapping) else getattr(thread, "config_updated_at", None)
    )
    if not isinstance(config_at, datetime):
        return False
    turn_at = decode_catalog_datetime(
        thread.get("latest_turn_created_at") if isinstance(thread, Mapping) else getattr(thread, "latest_turn_created_at", None)
    )
    return not isinstance(turn_at, datetime) or config_at >= turn_at


def _selected_model_from_thread(thread: Any) -> str | None:
    """Return the configured model selected for future Console turns."""
    if _thread_config_is_authoritative(thread):
        return _thread_config_str(thread, "model")
    if thread is not None:
        latest = thread.get("latest_turn_model") if isinstance(thread, Mapping) else getattr(thread, "latest_turn_model", None)
        if isinstance(latest, str) and latest.strip():
            return latest.strip()
    return _thread_config_str(thread, "model")


def _selected_effort_from_thread(thread: Any) -> str | None:
    """Return the configured reasoning effort selected for future Console turns."""
    if _thread_config_is_authoritative(thread):
        return _thread_config_str(thread, "effort")
    if thread is not None:
        latest = thread.get("latest_turn_effort") if isinstance(thread, Mapping) else getattr(thread, "latest_turn_effort", None)
        if isinstance(latest, str) and latest.strip():
            return latest.strip()
    return _thread_config_str(thread, "effort")


def _continued_from_session_id(catalog_facts: Mapping[str, Any]) -> str | None:
    """The session this one continues, from the live thread edge."""

    value = str(_primary_thread_facts(catalog_facts).get("parent_session_id") or "").strip()
    return value or None


def _continuation_kind(catalog_facts: Mapping[str, Any]) -> str | None:
    """How this session continues its parent; None for an ordinary root.

    Mirrors `_continuation_kind_for_thread` on the archive path so the two
    projections cannot disagree about what `root` means.
    """

    branch_kind = str(_primary_thread_facts(catalog_facts).get("branch_kind") or "").strip()
    if branch_kind and branch_kind != "root":
        return branch_kind
    return None


def _supported_operations(provider: str | None) -> set[str]:
    contract = contract_for_provider(provider)
    if contract is None:
        return set()
    operations = {
        operation for operation in ("send_input", "interrupt", "terminate", "tail_output") if bool(getattr(contract, operation, False))
    }
    if contract.reattach:
        operations.add("reattach")
    if contract.can_resume:
        operations.add("resume")
    # Branching forks the parent's thread rather than resuming it, so a build
    # that can resume is not thereby proven able to fork. Read the capability
    # the schema declares instead of inferring it from can_resume.
    if contract.fork_thread:
        operations.add("fork_thread")
    return operations


def _pending_interaction(catalog_facts: dict[str, Any]) -> dict[str, Any] | None:
    interaction = catalog_facts.get("pending_interaction")
    if not isinstance(interaction, dict):
        return None
    projection = interaction.get("projection")
    body = dict(projection) if isinstance(projection, dict) else {}
    body.update(
        {
            "id": interaction.get("id"),
            "session_id": interaction.get("session_id"),
            "runtime_key": interaction.get("runtime_key"),
            "kind": interaction.get("kind"),
            "status": interaction.get("status"),
            "provider": interaction.get("provider"),
            "can_respond": bool(interaction.get("can_respond")),
            "occurred_at": decode_catalog_datetime(interaction.get("occurred_at")),
            "last_seen_at": decode_catalog_datetime(interaction.get("last_seen_at")),
            "resolved_at": decode_catalog_datetime(interaction.get("resolved_at")),
            "expires_at": decode_catalog_datetime(interaction.get("expires_at")),
        }
    )
    return body


def _host_facts(catalog_facts: dict[str, Any], *, now: datetime) -> SessionHostFacts:
    heartbeat = catalog_facts.get("machine_heartbeat")
    if not isinstance(heartbeat, dict):
        return SessionHostFacts(state="unknown")
    observed_at = decode_catalog_datetime(heartbeat.get("received_at"))
    if observed_at is None:
        return SessionHostFacts(state="unknown")
    if bool(heartbeat.get("is_offline")):
        state = "offline"
    elif (now - observed_at).total_seconds() > DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS:
        state = "stale"
    else:
        state = "online"
    return SessionHostFacts(
        state=state,
        observed_at=observed_at,
    )


def _console_control_facts(
    *,
    session: LiveSessionCatalog,
    thread: LiveSessionThread | None,
    latest_console_turn: dict[str, Any] | None,
    owner_id: int | None,
    resume_facts: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Project Console action gates from catalog identity plus the channel registry."""

    target = session if (resume_facts or {}).get("shadow_import") else thread
    device_id = str(target.device_id or "").strip() if target is not None else ""
    cwd = str(target.cwd or "").strip() if target is not None else ""
    is_console_origin = str(session.origin_kind or "").strip().lower() == "console"
    if is_console_origin:
        native_thread_available = True
    else:
        provider_session_id = str((resume_facts or {}).get("provider_session_id") or "").strip()
        source_path = str((resume_facts or {}).get("source_path") or "").strip()
        imported = (resume_facts or {}).get("shadow_import") or getattr(thread, "origin_kind", None) == "shadow"
        needs_source = not imported and str(session.provider or "").strip().lower() in {"pi", "omp"}
        native_thread_available = bool(provider_session_id) and (not needs_source or bool(source_path))
    registry = get_machine_control_channel_registry()
    channel_info = registry.info(owner_id=owner_id, device_id=device_id) if (owner_id is not None and device_id) else None
    machine_online = channel_info is not None
    machine_name = (str(channel_info.machine_name or "").strip() or None) if channel_info is not None else None
    adapter_available = bool(
        machine_online
        and registry.supports(
            owner_id=owner_id,
            device_id=device_id,
            capability=f"{session.provider}.turn_start",
        )
    )
    interrupt_adapter_available = bool(
        machine_online
        and registry.supports(
            owner_id=owner_id,
            device_id=device_id,
            capability=f"{session.provider}.turn_interrupt",
        )
    )
    invocation_close_adapter_available = bool(
        machine_online
        and registry.supports(
            owner_id=owner_id,
            device_id=device_id,
            capability=f"{session.provider}.invocation_close",
        )
    )
    result = project_console_control(
        closed=session.closed_at is not None,
        execution_target_available=bool(device_id and cwd),
        native_thread_available=native_thread_available,
        turn_state=(latest_console_turn or {}).get("state"),
        machine_online=machine_online,
        adapter_available=adapter_available,
        interrupt_adapter_available=interrupt_adapter_available,
        invocation_close_adapter_available=invocation_close_adapter_available,
    ).as_catalog_facts()
    if machine_name:
        result["machine_name"] = machine_name
    return result


def _canonical_runtime_aliases(*, session_state, runtime_display) -> dict[str, Any]:
    """Derive deprecated detail aliases from the canonical served contract."""

    activity = session_state.activity
    display_state = runtime_display.state.value if runtime_display.state is not None else None
    return {
        "runtime_phase": None if activity.state == "unknown" else activity.state,
        "phase_started_at": activity.observed_at,
        "last_progress_at": activity.observed_at,
        "runtime_source": activity.source,
        "terminal_state": (session_state.disposition.close_reason if session_state.disposition.state == "closed" else None),
        "runtime_version": session_state.commit_seq,
        "status": "closed" if session_state.disposition.state == "closed" else display_state,
        "presence_state": display_state,
        "presence_tool": activity.tool,
        "presence_updated_at": activity.observed_at,
        "last_live_at": activity.observed_at,
        "display_phase": runtime_display.phase_label,
        "active_tool": activity.tool,
        "confidence": "live" if runtime_display.is_live else "stale" if runtime_display.has_signal else None,
    }


def project_catalog_session_facts(
    facts: dict[str, Any],
    *,
    observed_at: datetime,
    canonical_heads: list[dict[str, Any]] | None = None,
    commit_seq: int | None = None,
) -> SessionResponse:
    """Project one catalogd snapshot through the canonical state projector."""

    session = hydrate_catalog_row(LiveSessionCatalog, facts.get("catalog"))
    if session is None:
        raise ValueError("catalog session facts are missing catalog")
    card = hydrate_catalog_row(LiveTimelineCard, facts.get("card"))
    if card is None:
        card = LiveTimelineCard(
            session_id=session.session_id,
            provider=session.provider,
            environment=session.environment,
            project=session.project,
            device_id=session.device_id,
            cwd=session.cwd,
            started_at=session.started_at,
            last_activity_at=session.last_activity_at,
            summary_title=session.summary_title,
            first_user_message_preview=session.first_user_message_preview,
            user_messages=int(session.user_messages or 0),
            assistant_messages=int(session.assistant_messages or 0),
            tool_calls=int(session.tool_calls or 0),
            transcript_revision=int(session.transcript_revision or 0),
            archive_state="pending",
        )
    readiness_row = hydrate_catalog_row(LiveLaunchReadiness, facts.get("readiness"))
    readiness = project_live_launch_readiness(readiness_row) if readiness_row is not None else None
    thread = hydrate_catalog_row(LiveSessionThread, facts.get("primary_thread"))
    run = hydrate_catalog_row(LiveSessionRun, facts.get("latest_run"))
    connections = [
        row for payload in facts.get("connections") or [] if (row := hydrate_catalog_row(LiveSessionConnection, payload)) is not None
    ]
    capabilities = project_capabilities_from_rows(
        session_id=str(session.session_id),
        thread=thread,
        latest_run=run,
        connections=connections,
        now=observed_at,
    )
    # Build Console control facts unconditionally for any session with a primary
    # thread (or Console origin) so run-scoped Helm <-> Console transitions always
    # carry live turn_state, reachability, and adapter availability.
    resume_facts = facts.get("resume")
    shadow_import = isinstance(resume_facts, dict) and resume_facts.get("shadow_import") is True
    if shadow_import or thread is not None or str(session.origin_kind or "").strip() == "console":
        latest_console_turn = facts.get("latest_console_turn")
        owner_id = facts.get("owner_id")
        console_control = _console_control_facts(
            session=session,
            thread=thread,
            latest_console_turn=latest_console_turn if isinstance(latest_console_turn, dict) else None,
            owner_id=int(owner_id) if owner_id is not None else None,
            resume_facts=resume_facts if isinstance(resume_facts, dict) else None,
        )
        facts = {**facts, "console_control": console_control}
        has_active_helm = session_has_active_helm_ownership(
            latest_run_launch_origin=str(run.launch_origin or "") if run is not None else None,
            latest_run_ended_at=run.ended_at if run is not None else None,
            has_active_helm_connection=any(
                is_active_helm_connection(
                    released_at=conn.released_at,
                    acquisition_kind=str(conn.acquisition_kind or ""),
                    state=str(conn.state or ""),
                )
                for conn in connections
            ),
        )
        is_console_now = not has_active_helm and (
            str(session.origin_kind or "").strip() == "console"
            or (run is not None and str(run.launch_origin or "") == CONSOLE_RUN_LAUNCH_ORIGIN)
            or (run is not None and run.ended_at is not None and session.closed_at is None)
        )
        if is_console_now:
            capabilities = project_console_turn_capabilities(
                capabilities,
                closed=session.closed_at is not None,
                execution_target_available=bool(
                    thread is not None
                    and str(thread.device_id or "").strip()
                    and str(thread.cwd or "").strip()
                    and console_control.get("start_turn_blocked_by") != "native_thread_missing"
                ),
                turn_state=console_control["turn_state"],
                machine_online=bool(console_control["machine_online"]),
                adapter_available=bool(console_control["adapter_available"]),
                interrupt_adapter_available=bool(console_control["interrupt_adapter_available"]),
            )
    return _response_from_catalog(
        session,
        card,
        readiness=readiness,
        capability_flags=capabilities,
        now=observed_at,
        catalog_facts=facts,
        canonical_heads=canonical_heads,
        commit_seq=commit_seq,
    )


def _continuation_lineage(catalog_facts: Mapping[str, Any] | None) -> dict[str, Any] | None:
    if not isinstance(catalog_facts, Mapping):
        return None
    raw = catalog_facts.get("continuation_lineage")
    return dict(raw) if isinstance(raw, Mapping) else None


def _inherited_continuation_titles(
    session: LiveSessionCatalog,
    card: LiveTimelineCard,
    catalog_facts: Mapping[str, Any] | None,
) -> tuple[str | None, str | None, str | None, str | None]:
    """Return `(anchor_title, anchor_title_source, summary_title, first_user_message_preview)`.

    A continuation child inherits its root thread's title unless the user
    explicitly renamed the session (`anchor_title_source == "user"`).
    """

    lineage = _continuation_lineage(catalog_facts)
    is_continuation = _continuation_kind(catalog_facts or {}) == "continuation" or (
        lineage is not None and str(lineage.get("root_session_id") or "") != str(session.session_id)
    )
    own_anchor = session.anchor_title
    own_source = getattr(session, "anchor_title_source", None)
    own_summary = card.summary_title or session.summary_title
    own_first = card.first_user_message_preview or session.first_user_message_preview
    if not is_continuation or lineage is None or (own_anchor and own_source == "user"):
        return own_anchor, own_source, own_summary, own_first

    root_anchor = lineage.get("root_anchor_title")
    root_source = lineage.get("root_anchor_title_source")
    root_summary = lineage.get("root_summary_title")
    root_first = lineage.get("root_first_user_message_preview")
    eff_anchor = str(root_anchor) if root_anchor else (str(root_summary) if root_summary else own_anchor)
    eff_source = str(root_source) if root_anchor and root_source else ("ai" if root_anchor or root_summary else own_source)
    eff_summary = str(root_summary) if root_summary else (eff_anchor or own_summary)
    eff_first = str(root_first) if root_first else own_first
    return eff_anchor, eff_source, eff_summary, eff_first


def _title_projection(
    session: LiveSessionCatalog,
    card: LiveTimelineCard,
    *,
    catalog_facts: dict[str, Any] | None = None,
) -> tuple[str, str, str]:
    """Project one headline and its lifecycle from the same trusted facts.

    ``anchor_title`` is the sole AI-title authority. ``summary_title`` remains
    useful summary/search data, but it may drift and must not make title debt
    look complete. Keeping display, state, and source in one projection avoids
    the three fields silently choosing different authorities.
    """

    user_messages, assistant_messages, tool_calls = _message_counts(session, card)
    eff_anchor, eff_anchor_source, _eff_summary, raw_first_user_message = _inherited_continuation_titles(session, card, catalog_facts)
    first_user_message = sanitize_timeline_title(raw_first_user_message, max_words=6)
    raw_console_prompt = (
        catalog_facts.get("console_prompt_preview")
        if str(session.origin_kind or "").strip() == "console" and catalog_facts is not None
        else None
    )
    console_prompt = sanitize_timeline_title(raw_console_prompt, max_words=6) if isinstance(raw_console_prompt, str) else None

    title_error = str(session.title_last_error or "").strip()
    trusted_anchor = None if (title_error and eff_anchor == session.anchor_title) else sanitize_timeline_title(eff_anchor, max_words=6)
    title = resolve_timeline_title(
        anchor_title=trusted_anchor,
        first_user_message=first_user_message,
        project=session.project,
        console_prompt=console_prompt,
        git_branch=session.git_branch,
        provider=session.provider,
        user_messages=user_messages,
        assistant_messages=assistant_messages,
        tool_calls=tool_calls,
    )
    title_state, title_source = resolve_title_provenance(
        anchor_title=trusted_anchor,
        first_user_message=raw_first_user_message,
        user_messages=user_messages,
        title_retry_at=session.title_retry_at,
        title_last_error=None if trusted_anchor else session.title_last_error,
        console_prompt=console_prompt,
        anchor_title_source=eff_anchor_source,
    )
    return title, title_state, title_source


def _title(session: LiveSessionCatalog, card: LiveTimelineCard) -> str:
    return _title_projection(session, card)[0]


def _message_counts(session: LiveSessionCatalog, card: LiveTimelineCard) -> tuple[int, int, int]:
    return (
        max(int(session.user_messages or 0), int(card.user_messages or 0)),
        max(int(session.assistant_messages or 0), int(card.assistant_messages or 0)),
        max(int(session.tool_calls or 0), int(card.tool_calls or 0)),
    )


def _title_source(session: LiveSessionCatalog, card: LiveTimelineCard) -> str:
    return _title_projection(session, card)[2]


def _title_state(session: LiveSessionCatalog, card: LiveTimelineCard) -> str:
    return _title_projection(session, card)[1]


def _project_session_state(
    *,
    session: LiveSessionCatalog,
    card: LiveTimelineCard,
    readiness: LiveLaunchReadinessView | None,
    capability_flags: KernelSessionCapabilities,
    last_activity_at: datetime,
    now: datetime,
    catalog_facts: dict[str, Any],
    canonical_heads: list[dict[str, Any]] | None,
    commit_seq: int | None,
):
    pause_request = _pending_interaction(catalog_facts)
    transcript = project_transcript_facts(
        session=session,
        last_activity_at=last_activity_at,
        user_messages=int(card.user_messages or 0),
        assistant_messages=int(card.assistant_messages or 0),
        archive_state=card.archive_state,
        live_observation=bool(capability_flags.observe_only),
        source_revision=(catalog_facts.get("transcript_coordinates") or {}).get("source_revision"),
        durable_revision=(catalog_facts.get("transcript_coordinates") or {}).get("durable_revision"),
        render_revision=(catalog_facts.get("transcript_coordinates") or {}).get("render_revision"),
        transcript_revision=(catalog_facts.get("transcript_coordinates") or {}).get("transcript_revision"),
        transcript_last_append_at=decode_catalog_datetime((catalog_facts.get("transcript_coordinates") or {}).get("last_append_at")),
    )
    return project_served_session_state_facts(
        session_id=str(session.session_id),
        commit_seq=commit_seq or 0,
        catalog_facts=catalog_facts,
        heads=canonical_heads or (),
        supported_operations=_supported_operations(session.provider),
        pending_interaction=project_pending_interaction_facts(pause_request),
        transcript=transcript,
        host=_host_facts(catalog_facts, now=now),
        now=now,
    )


def _pending_response_from_catalog(
    session: LiveSessionCatalog,
    card: LiveTimelineCard,
    *,
    readiness: LiveLaunchReadinessView,
    capability_flags: KernelSessionCapabilities,
    now: datetime,
    catalog_facts: dict[str, Any],
    canonical_heads: list[dict[str, Any]] | None,
    commit_seq: int | None,
):
    response = build_live_launch_placeholder_response(readiness)
    title, title_state, title_source = _title_projection(session, card, catalog_facts=catalog_facts)
    ended_at = normalize_utc(session.ended_at)
    last_activity_at = normalize_utc(card.last_activity_at) or normalize_utc(session.last_activity_at) or response.started_at
    capabilities = response.capabilities
    session_state = _project_session_state(
        session=session,
        card=card,
        readiness=readiness,
        capability_flags=capability_flags,
        last_activity_at=last_activity_at,
        now=now,
        catalog_facts=catalog_facts,
        canonical_heads=canonical_heads,
        commit_seq=commit_seq,
    )
    runtime_display = build_compat_runtime_display_response(
        session_state=session_state,
        pause_request=_pending_interaction(catalog_facts),
        now=now,
    )
    console_control = catalog_facts.get("console_control") if isinstance(catalog_facts.get("console_control"), Mapping) else {}
    target_machine_name = (
        str(console_control.get("machine_name") or "").strip()
        or str(session.device_name or "").strip()
        or str(session.device_id or "").strip()
        or None
    )
    target_machine_online = bool(console_control["machine_online"]) if isinstance(console_control.get("machine_online"), bool) else None
    capabilities = project_compat_capabilities_from_state(
        capabilities,
        session_state,
        provider=session.provider,
        host_label=target_machine_name,
        machine_online=target_machine_online,
        permission_mode=session.permission_mode,
        permission_mode_source=session.permission_mode_source,
    )
    canonical_aliases = _canonical_runtime_aliases(session_state=session_state, runtime_display=runtime_display)
    primary_thread = _primary_thread_facts(catalog_facts)
    selected_model = _selected_model_from_thread(primary_thread)
    selected_effort = _selected_effort_from_thread(primary_thread)
    norm_provider_facts = provider_facts_from_rows(catalog_facts.get("provider_facts"))
    hud = project_session_hud(
        norm_provider_facts,
        catalog_facts.get("runtime_meta"),
        delegation=session_state.delegation,
        base_hud={"provider": session.provider},
    )
    execution_lifetime = readiness.execution_lifetime
    lineage = _continuation_lineage(catalog_facts)
    eff_anchor, _eff_source, eff_summary, eff_first = _inherited_continuation_titles(session, card, catalog_facts)
    root_sid = str(lineage["root_session_id"]) if lineage and lineage.get("root_session_id") else str(session.session_id)
    head_sid = str(lineage["head_session_id"]) if lineage and lineage.get("head_session_id") else str(session.session_id)
    cont_count = int(lineage["continuation_count"]) if lineage and lineage.get("continuation_count") else 1
    pending_response = response.model_copy(
        update={
            "provider": session.provider,
            "origin_kind": session.origin_kind,
            "project": session.project,
            "device_id": session.device_id,
            "environment": session.environment,
            "cwd": session.cwd,
            "git_repo": session.git_repo,
            "git_branch": session.git_branch,
            "started_at": normalize_utc(session.started_at) or response.started_at,
            "ended_at": ended_at,
            "user_messages": int(card.user_messages or 0),
            "assistant_messages": int(card.assistant_messages or 0),
            "tool_calls": int(card.tool_calls or 0),
            "last_activity_at": last_activity_at,
            "timeline_anchor_at": session_state.activity.observed_at or last_activity_at,
            "runtime_phase": canonical_aliases["runtime_phase"],
            "phase_started_at": canonical_aliases["phase_started_at"],
            "last_progress_at": canonical_aliases["last_progress_at"],
            "runtime_source": canonical_aliases["runtime_source"],
            "terminal_state": canonical_aliases["terminal_state"],
            "runtime_version": canonical_aliases["runtime_version"],
            "status": canonical_aliases["status"],
            "presence_state": canonical_aliases["presence_state"],
            "presence_tool": canonical_aliases["presence_tool"],
            "presence_updated_at": canonical_aliases["presence_updated_at"],
            "last_live_at": canonical_aliases["last_live_at"],
            "display_phase": canonical_aliases["display_phase"],
            "active_tool": canonical_aliases["active_tool"],
            "confidence": canonical_aliases["confidence"],
            "summary": session.summary,
            "selected_model": selected_model,
            "selected_effort": selected_effort,
            "last_turn": project_last_turn(norm_provider_facts, {}) if norm_provider_facts else None,
            "recap": project_recap(norm_provider_facts) if norm_provider_facts else None,
            "goal": project_goal(norm_provider_facts) if norm_provider_facts else None,
            "checklist": (
                project_checklist(
                    norm_provider_facts,
                    last_user_input_at=latest_user_turn_at(
                        session_state.last_user_input_at,
                        session_state.turn.started_at if session_state.turn is not None else None,
                    ),
                    activity_state=session_state.activity.state,
                )
                if norm_provider_facts
                else None
            ),
            "usage_latest": hud["usage_latest"],
            "permission_mode": hud["permission_mode"],
            "provider_title": hud["provider_title"],
            "worktree": hud["worktree"],
            "session_crons": hud["session_crons"],
            "pending_background_agent_count": hud["pending_background_agent_count"],
            "summary_title": eff_summary,
            "anchor_title": eff_anchor,
            "timeline_title": title,
            "title_state": title_state,
            "title_source": title_source,
            "hidden_from_default_timeline": bool(session.hidden_from_default_timeline),
            "launch_actor": session.launch_actor,
            "launch_surface": session.launch_surface,
            "summary_status": "ready" if session.summary else "unavailable",
            "first_user_message": eff_first,
            "thread_root_session_id": root_sid,
            "thread_head_session_id": head_sid,
            "thread_continuation_count": cont_count,
            "continued_from_session_id": _continued_from_session_id(catalog_facts),
            "continuation_kind": _continuation_kind(catalog_facts),
            "origin_label": session.environment,
            "home_label": session.device_name or session.device_id,
            "is_writable_head": session_state.disposition.state == "open" and head_sid == str(session.session_id),
            "capabilities": capabilities,
            "session_state": session_state,
            "runtime_display": runtime_display,
            "timeline_card": build_session_timeline_card_response(session_state=session_state),
            "execution_lifetime": execution_lifetime,
        }
    )
    pending_response._continuation_lineage = lineage
    return pending_response


def _pending_placeholder_is_current(readiness: LiveLaunchReadinessView | None, *, now: datetime) -> bool:
    if readiness is None:
        return False
    if readiness.launch_state in {"launch_failed", "launch_orphaned"}:
        return True
    updated_at = normalize_utc(readiness.updated_at)
    return updated_at is not None and now - updated_at <= TRANSCRIPT_SYNC_DISPLAY_WINDOW


def _response_from_catalog(
    session: LiveSessionCatalog,
    card: LiveTimelineCard,
    *,
    readiness: LiveLaunchReadinessView | None,
    capability_flags: KernelSessionCapabilities,
    now: datetime,
    catalog_facts: dict[str, Any],
    canonical_heads: list[dict[str, Any]] | None,
    commit_seq: int | None,
) -> SessionResponse:
    if card.archive_state == "pending" and _pending_placeholder_is_current(readiness, now=now):
        assert readiness is not None
        return _pending_response_from_catalog(
            session,
            card,
            readiness=readiness,
            capability_flags=capability_flags,
            now=now,
            catalog_facts=catalog_facts,
            canonical_heads=canonical_heads,
            commit_seq=commit_seq,
        )

    started_at = normalize_utc(session.started_at) or now
    ended_at = normalize_utc(session.ended_at)
    last_activity_at = normalize_utc(card.last_activity_at) or normalize_utc(session.last_activity_at) or started_at
    session_state = _project_session_state(
        session=session,
        card=card,
        readiness=readiness,
        capability_flags=capability_flags,
        last_activity_at=last_activity_at,
        now=now,
        catalog_facts=catalog_facts,
        canonical_heads=canonical_heads,
        commit_seq=commit_seq,
    )
    runtime_display = build_compat_runtime_display_response(
        session_state=session_state,
        pause_request=_pending_interaction(catalog_facts),
        now=now,
    )
    capabilities = build_session_capabilities_response(
        session=session,
        capability_flags=capability_flags,
        session_state=session_state,
        kernel_capabilities=capability_flags,
        session_mode=session_state.mode,
    )
    console_control = catalog_facts.get("console_control") if isinstance(catalog_facts.get("console_control"), Mapping) else {}
    target_machine_name = (
        str(console_control.get("machine_name") or "").strip()
        or str(session.device_name or "").strip()
        or str(session.device_id or "").strip()
        or None
    )
    target_machine_online = bool(console_control["machine_online"]) if isinstance(console_control.get("machine_online"), bool) else None
    capabilities = project_compat_capabilities_from_state(
        capabilities,
        session_state,
        provider=session.provider,
        host_label=target_machine_name,
        machine_online=target_machine_online,
        permission_mode=session.permission_mode,
        permission_mode_source=session.permission_mode_source,
    )
    canonical_aliases = _canonical_runtime_aliases(session_state=session_state, runtime_display=runtime_display)
    title, title_state, title_source = _title_projection(session, card, catalog_facts=catalog_facts)
    primary_thread = _primary_thread_facts(catalog_facts)
    selected_model = _selected_model_from_thread(primary_thread)
    selected_effort = _selected_effort_from_thread(primary_thread)
    norm_provider_facts = provider_facts_from_rows(catalog_facts.get("provider_facts"))
    hud = project_session_hud(
        norm_provider_facts,
        catalog_facts.get("runtime_meta"),
        delegation=session_state.delegation,
        base_hud={"provider": session.provider},
    )
    lineage = _continuation_lineage(catalog_facts)
    eff_anchor, _eff_source, eff_summary, eff_first = _inherited_continuation_titles(session, card, catalog_facts)
    root_sid = str(lineage["root_session_id"]) if lineage and lineage.get("root_session_id") else str(session.session_id)
    head_sid = str(lineage["head_session_id"]) if lineage and lineage.get("head_session_id") else str(session.session_id)
    cont_count = int(lineage["continuation_count"]) if lineage and lineage.get("continuation_count") else 1
    response = SessionResponse(
        id=str(session.session_id),
        origin_kind=session.origin_kind,
        provider=session.provider,
        project=session.project,
        device_id=session.device_id,
        environment=session.environment,
        cwd=session.cwd,
        git_repo=session.git_repo,
        git_branch=session.git_branch,
        started_at=started_at,
        ended_at=ended_at,
        user_messages=int(card.user_messages or 0),
        assistant_messages=int(card.assistant_messages or 0),
        tool_calls=int(card.tool_calls or 0),
        last_activity_at=last_activity_at,
        timeline_anchor_at=session_state.activity.observed_at or last_activity_at,
        runtime_phase=canonical_aliases["runtime_phase"],
        phase_started_at=canonical_aliases["phase_started_at"],
        last_progress_at=canonical_aliases["last_progress_at"],
        runtime_source=canonical_aliases["runtime_source"],
        terminal_state=canonical_aliases["terminal_state"],
        runtime_version=canonical_aliases["runtime_version"],
        status=canonical_aliases["status"],
        presence_state=canonical_aliases["presence_state"],
        presence_tool=canonical_aliases["presence_tool"],
        presence_updated_at=canonical_aliases["presence_updated_at"],
        last_live_at=canonical_aliases["last_live_at"],
        display_phase=canonical_aliases["display_phase"],
        active_tool=canonical_aliases["active_tool"],
        confidence=canonical_aliases["confidence"],
        summary=session.summary,
        summary_title=eff_summary,
        anchor_title=eff_anchor,
        timeline_title=title,
        title_state=title_state,
        title_source=title_source,
        hidden_from_default_timeline=bool(session.hidden_from_default_timeline),
        launch_actor=session.launch_actor,
        launch_surface=session.launch_surface,
        summary_status="ready" if session.summary else "unavailable",
        first_user_message=eff_first,
        thread_root_session_id=root_sid,
        thread_head_session_id=head_sid,
        selected_model=selected_model,
        selected_effort=selected_effort,
        last_turn=project_last_turn(norm_provider_facts, {}) if norm_provider_facts else None,
        recap=project_recap(norm_provider_facts) if norm_provider_facts else None,
        goal=project_goal(norm_provider_facts) if norm_provider_facts else None,
        checklist=(
            project_checklist(
                norm_provider_facts,
                last_user_input_at=latest_user_turn_at(
                    session_state.last_user_input_at,
                    session_state.turn.started_at if session_state.turn is not None else None,
                ),
                activity_state=session_state.activity.state,
            )
            if norm_provider_facts
            else None
        ),
        usage_latest=hud["usage_latest"],
        permission_mode=hud["permission_mode"],
        provider_title=hud["provider_title"],
        worktree=hud["worktree"],
        session_crons=hud["session_crons"],
        pending_background_agent_count=hud["pending_background_agent_count"],
        thread_continuation_count=cont_count,
        # The live thread carries the edge from create time, which is the only
        # place a branch's parentage exists until its first ingest. The legacy
        # archive projection reads the same two columns off SessionThread; this
        # path served None for both, so a branch looked unrelated to its parent
        # for exactly as long as the user was watching it start.
        continued_from_session_id=_continued_from_session_id(catalog_facts),
        continuation_kind=_continuation_kind(catalog_facts),
        origin_label=session.environment,
        home_label=capability_flags.home_label,
        is_writable_head=runtime_display.lifecycle != "closed" and head_sid == str(session.session_id),
        capabilities=capabilities,
        session_state=session_state,
        runtime_display=runtime_display,
        timeline_card=build_session_timeline_card_response(session_state=session_state),
        user_hidden_from_timeline=bool(session.user_hidden_from_timeline),
        execution_lifetime=readiness.execution_lifetime if readiness is not None else None,
    )
    response._continuation_lineage = lineage
    return response


def list_live_catalog_timeline(
    *,
    params: TimelineSessionListParams,
    owner_id: int,
    session_ids: list[str] | None = None,
    single_attempt: bool = False,
) -> TimelineSessionsListResponse:
    """List timeline cards from one catalogd-owned SQLite snapshot.

    With ``session_ids``, only those sessions are read, under the same
    admission rules and with no page cut: the cards that still belong on this
    timeline. ``total`` then counts only those cards. ``single_attempt`` is
    the catalog gateway's: one bounded attempt, no retry.
    """

    if type(owner_id) is not int or owner_id <= 0:
        raise CatalogReadError("canonical_owner_required", "Canonical timeline projection requires an owner-scoped request.")

    # A mode with no query has nothing to search; only an actual query
    # needs the archive path.
    if params.query is not None:
        raise ValueError("search_requires_archive")
    snapshot_params = {
        "project": params.project,
        "provider": params.provider,
        "environment": params.environment,
        "include_test": params.include_test,
        "hide_autonomous": params.hide_autonomous,
        "include_automation": params.include_automation,
        "include_hidden": params.include_hidden,
        "device_id": params.device_id,
        "days_back": params.days_back,
        "limit": params.limit,
        "offset": params.offset,
    }
    if session_ids is not None:
        snapshot_params["session_ids"] = list(session_ids)
    snapshot = canonical_timeline_snapshot(snapshot_params, owner_id=owner_id, single_attempt=single_attempt)
    return project_catalog_timeline_snapshot(snapshot)


def _bounded_heads(row: Mapping[str, Any], *, surface: str) -> Any:
    """Return a row's state fact heads, or no evidence when they were truncated.

    A session whose state facts overflow the bounded read projects as if no
    state evidence exists: it reads as unknown and offers no control, instead
    of failing the whole page it shares with every other session.
    """

    if row.get("heads_truncated") is not True:
        return row.get("heads")
    facts = row.get("facts") if isinstance(row.get("facts"), Mapping) else row.get("legacy_facts")
    session_id = None
    for family in ("catalog", "session"):
        family_facts = facts.get(family) if isinstance(facts, Mapping) else None
        if isinstance(family_facts, Mapping) and family_facts.get("session_id"):
            session_id = family_facts["session_id"]
            break
    shadow_fact_head_limit_exceeded_total.labels(surface=surface).inc()
    if _head_limit_log_due(str(session_id or "<unknown>")):
        logger.warning(
            "shadow_fact_head_limit_exceeded: projecting %s session %s without state evidence",
            surface,
            session_id or "<unknown>",
            extra={"event": "shadow_fact_head_limit_exceeded", "surface": surface, "session_id": session_id},
        )
    return []


_HEAD_LIMIT_LOG_INTERVAL_SECONDS = 300.0
_HEAD_LIMIT_LOG_MAX_SESSIONS = 1024
_head_limit_last_logged: dict[str, float] = {}
_head_limit_lock = threading.Lock()


def _head_limit_log_due(session_id: str) -> bool:
    """At most one warning per session per five minutes; the counter has the rate."""

    now = time.monotonic()
    with _head_limit_lock:
        last = _head_limit_last_logged.get(session_id)
        if last is not None and now - last < _HEAD_LIMIT_LOG_INTERVAL_SECONDS:
            return False
        if len(_head_limit_last_logged) >= _HEAD_LIMIT_LOG_MAX_SESSIONS:
            _head_limit_last_logged.clear()
        _head_limit_last_logged[session_id] = now
        return True


_TIMELINE_ROW_CACHE_MAX = 4096
_DEFAULT_PROJECT_CATALOG_SESSION_FACTS = project_catalog_session_facts
_timeline_row_cache_lock = threading.Lock()
_timeline_row_cache: OrderedDict[tuple[Any, ...], tuple[SessionResponse, datetime, datetime | None]] = OrderedDict()


def clear_timeline_row_projection_cache() -> None:
    with _timeline_row_cache_lock:
        _timeline_row_cache.clear()


def _console_registry_cache_key(facts: Mapping[str, Any]) -> tuple[Any, ...]:
    catalog = facts.get("catalog") if isinstance(facts.get("catalog"), Mapping) else {}
    thread = facts.get("primary_thread") if isinstance(facts.get("primary_thread"), Mapping) else {}
    owner_id = facts.get("owner_id")
    device_id = str((thread.get("device_id") if thread else None) or catalog.get("device_id") or "").strip()
    provider = str(catalog.get("provider") or "").strip()
    if not isinstance(owner_id, int) or not device_id:
        return (False, False, False, False)
    registry = get_machine_control_channel_registry()
    online = bool(registry.is_online(owner_id=owner_id, device_id=device_id))
    if not online:
        return (False, False, False, False)
    return (
        True,
        bool(registry.supports(owner_id=owner_id, device_id=device_id, capability=f"{provider}.turn_start")),
        bool(registry.supports(owner_id=owner_id, device_id=device_id, capability=f"{provider}.turn_interrupt")),
        bool(registry.supports(owner_id=owner_id, device_id=device_id, capability=f"{provider}.invocation_close")),
    )


def _earliest_projection_expiry(
    projected: SessionResponse,
    *,
    facts: Mapping[str, Any],
    observed_at: datetime,
) -> datetime | None:
    """Earliest timestamp at which the cached projection could change solely due to clock."""
    candidates: list[datetime] = []
    state = projected.session_state
    for axis in (state.activity, state.delegation, state.control):
        valid_until = getattr(axis, "valid_until", None)
        if isinstance(valid_until, datetime):
            candidates.append(valid_until)
    hb = facts.get("machine_heartbeat")
    if isinstance(hb, Mapping) and not hb.get("is_offline"):
        received = decode_catalog_datetime(hb.get("received_at"))
        if isinstance(received, datetime):
            hb_expiry = received + timedelta(seconds=DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS)
            if hb_expiry > observed_at:
                candidates.append(hb_expiry)
    return min(candidates) if candidates else None


def _row_projection_cache_key(
    facts: Mapping[str, Any],
    canonical_heads: Any,
    *,
    has_heads: bool,
    observed_at: datetime,
) -> tuple[Any, ...]:
    """Key a row's projection on everything it depends on.

    The Machine Agent heartbeat's ``received_at`` moves every few seconds on
    every row of an online machine, so keying on it made the cache miss on
    every read (david010, 2026-12-14: 0 of 50 rows hit between reads 1.5 s
    apart). The projection reads it only as the host state it implies at
    ``observed_at`` and as ``host.observed_at``; the key carries the state and
    a hit rebinds ``host.observed_at`` (``_rebind_cached_host``).
    """

    catalog = facts.get("catalog") if isinstance(facts.get("catalog"), Mapping) else {}
    session_id = str(catalog.get("session_id") or "")
    heartbeat = facts.get("machine_heartbeat")
    if isinstance(heartbeat, Mapping) and "received_at" in heartbeat:
        facts = {
            **facts,
            "machine_heartbeat": {
                **{key: value for key, value in heartbeat.items() if key != "received_at"},
                "host_state": _host_facts(dict(facts), now=observed_at).state,
            },
        }
    digest = blake2b(
        json.dumps(
            {"f": facts, "h": canonical_heads if has_heads else None},
            sort_keys=True,
            separators=(",", ":"),
            default=str,
        ).encode("utf-8"),
        digest_size=16,
    ).digest()
    return (session_id, has_heads, _console_registry_cache_key(facts), digest)


def _rebind_cached_host(projected: SessionResponse, *, facts: Mapping[str, Any], observed_at: datetime) -> SessionResponse:
    """Give a cached projection this read's ``host.observed_at`` (its state is in the key)."""

    host = _host_facts(dict(facts), now=observed_at)
    state = projected.session_state
    if state.host == host:
        return projected
    next_state = state.model_copy(update={"host": host})
    return projected.model_copy(update={"session_state": next_state})


def _rebind_cached_commit_seq(projected: SessionResponse, *, commit_seq: int | None) -> SessionResponse:
    if commit_seq is None or projected.session_state.commit_seq == commit_seq:
        return projected
    next_state = projected.session_state.model_copy(update={"commit_seq": commit_seq})
    return projected.model_copy(update={"session_state": next_state, "runtime_version": commit_seq})


def project_catalog_timeline_row(
    row: Mapping[str, Any],
    *,
    observed_at: datetime,
    commit_seq: int,
    surface: str,
) -> SessionResponse:
    """Project one timeline snapshot row through the served state projector.

    Every surface that lists sessions from a timeline snapshot (the timeline
    itself, the wall and the peers built on it) goes through this, so they
    cannot disagree about a session's state.
    """

    canonical_heads = _bounded_heads(row, surface=surface)
    has_heads = isinstance(canonical_heads, list)
    effective_commit_seq = commit_seq if has_heads else None
    facts = row["facts"]
    use_cache = project_catalog_session_facts is _DEFAULT_PROJECT_CATALOG_SESSION_FACTS
    cache_key: tuple[Any, ...] | None = None
    if use_cache:
        cache_key = _row_projection_cache_key(facts, canonical_heads, has_heads=has_heads, observed_at=observed_at)
        with _timeline_row_cache_lock:
            cached = _timeline_row_cache.get(cache_key)
            if cached is not None:
                cached_response, cached_observed_at, earliest_expiry = cached
                if observed_at >= cached_observed_at and (earliest_expiry is None or observed_at < earliest_expiry):
                    _timeline_row_cache.move_to_end(cache_key)
                    projected = _rebind_cached_commit_seq(cached_response, commit_seq=effective_commit_seq)
                    projected = _rebind_cached_host(projected, facts=facts, observed_at=observed_at)
                    record_served_state(projected, surface=surface)
                    return projected

    projected = project_catalog_session_facts(
        facts,
        observed_at=observed_at,
        canonical_heads=canonical_heads if has_heads else None,
        commit_seq=effective_commit_seq,
    )
    if use_cache and cache_key is not None and isinstance(projected, SessionResponse):
        earliest_expiry = _earliest_projection_expiry(projected, facts=facts, observed_at=observed_at)
        if earliest_expiry is None or earliest_expiry > observed_at:
            with _timeline_row_cache_lock:
                _timeline_row_cache[cache_key] = (projected, observed_at, earliest_expiry)
                _timeline_row_cache.move_to_end(cache_key)
                while len(_timeline_row_cache) > _TIMELINE_ROW_CACHE_MAX:
                    _timeline_row_cache.popitem(last=False)
    record_served_state(projected, surface=surface)
    return projected


def project_catalog_timeline_snapshot(snapshot: dict[str, Any]) -> TimelineSessionsListResponse:
    """Project a raw catalogd timeline snapshot without any storage access."""

    observed_at = decode_catalog_datetime(snapshot.get("observed_at"))
    if not isinstance(observed_at, datetime):
        raise ValueError("catalog timeline snapshot is missing observed_at")
    cards: list[TimelineSessionCardResponse] = []
    commit_seq = int(snapshot.get("commit_seq") or 0)
    for row in snapshot.get("rows") or []:
        projected = project_catalog_timeline_row(row, observed_at=observed_at, commit_seq=commit_seq, surface="timeline")
        lineage = getattr(projected, "_continuation_lineage", None)
        continuation_count = int(getattr(projected, "thread_continuation_count", 1) or 1)
        if continuation_count > 1:
            thread_id = str(getattr(projected, "thread_root_session_id", None) or projected.id)
        else:
            thread_id = str(row.get("thread_id") or projected.id)
        started_origin = (
            str(lineage["root_origin_label"])
            if isinstance(lineage, Mapping) and lineage.get("root_origin_label")
            else (projected.origin_label or projected.environment)
        )
        head_origin = (
            str(lineage["head_origin_label"])
            if isinstance(lineage, Mapping) and lineage.get("head_origin_label")
            else (projected.origin_label or projected.environment)
        )
        cards.append(
            TimelineSessionCardResponse(
                thread_id=thread_id,
                timeline_anchor_at=projected.timeline_anchor_at,
                head=projected,
                continuation_count=continuation_count,
                started_origin_label=started_origin,
                head_origin_label=head_origin,
            )
        )
    return TimelineSessionsListResponse(
        sessions=cards,
        total=int(snapshot.get("total") or 0),
        has_real_sessions=bool(snapshot.get("has_real_sessions")),
    )


def _timeline_card_signature(card: TimelineSessionCardResponse) -> str:
    """Return a change signature that excludes the global catalog watermark.

    ``session_state.commit_seq`` and the compatibility ``runtime_version`` are
    catalog-wide coordinates. They advance when any session changes, so using
    them as card identity makes every visible card look changed on every wake.
    The payload still carries those coordinates when the session itself emits;
    they simply do not force unrelated cards onto the browser stream.
    """

    return _timeline_payload_signature(card.model_dump(mode="json"))


def _timeline_payload_signature(payload: dict[str, Any]) -> str:
    """``_timeline_card_signature`` of an already dumped card; leaves ``payload`` intact."""

    projection = payload.get("head")
    if isinstance(projection, dict):
        projection = {key: value for key, value in projection.items() if key != "runtime_version"}
        state = projection.get("session_state")
        if isinstance(state, dict):
            projection["session_state"] = {key: value for key, value in state.items() if key != "commit_seq"}
        payload = {**payload, "head": projection}
    return json.dumps(payload, sort_keys=True, separators=(",", ":"))


# ---------------------------------------------------------------------------
# Shared reads for the list streams
# ---------------------------------------------------------------------------

# catalogd's session.timeline.list.v2 reads at most this many session ids.
TIMELINE_TARGETED_READ_LIMIT = 200

# The listing filters a timeline read applies. A targeted read (named session
# ids) ignores limit and offset, so subscribers with different page sizes
# share it; a page read shares only with the same limit and offset.
_TIMELINE_FILTER_FIELDS = (
    "project",
    "provider",
    "environment",
    "include_test",
    "hide_autonomous",
    "include_automation",
    "include_hidden",
    "device_id",
    "days_back",
    "query",
)


class _SharedCard:
    """One projected card, dumped, signed and serialized at most once for every subscriber."""

    def __init__(self, card: TimelineSessionCardResponse) -> None:
        self.card = card
        self.session_id = str(card.head.id)

    @cached_property
    def _payload(self) -> dict[str, Any]:
        return self.card.model_dump(mode="json")

    @cached_property
    def timeline_signature(self) -> str:
        return _timeline_payload_signature(self._payload)

    @cached_property
    def session_json(self) -> str:
        return json.dumps(self._payload)

    @cached_property
    def machine_delta(self) -> tuple[dict[str, Any], str]:
        """The machine stream's delta (without a wake's fanout) and its signature."""

        head = self.card.head
        delta = project_machine_session_delta(head, commit_seq=head.session_state.commit_seq, canonical=True)
        return delta, _machine_session_delta_signature(delta)


class _SharedTimelineRead:
    def __init__(self, response: TimelineSessionsListResponse) -> None:
        self.response = response
        self.cards = [_SharedCard(card) for card in response.sessions]
        self.by_session = {card.session_id: card for card in self.cards}


def _read_timeline_for_hub(params, owner_id: int, session_ids: list[str] | None, single_attempt: bool) -> _SharedTimelineRead:
    kwargs: dict[str, Any] = {"params": params, "owner_id": owner_id}
    if session_ids is not None:
        kwargs["session_ids"] = session_ids
    if single_attempt:
        kwargs["single_attempt"] = True
    return _SharedTimelineRead(list_live_catalog_timeline(**kwargs))


async def _shared_timeline_read(
    params,
    *,
    owner_id: int,
    session_ids: list[str] | None = None,
    single_attempt: bool = False,
) -> _SharedTimelineRead:
    """One timeline read shared by every list stream subscriber that asks for it at once.

    Subscribers woken by the same burst ask together; those with the same
    owner and filters get one catalog call, with the union of their session
    ids, and the same projected cards. See ``timeline_read_hub``.
    """

    filters = tuple(getattr(params, name, None) for name in _TIMELINE_FILTER_FIELDS)
    page = None if session_ids is not None else (getattr(params, "limit", None), getattr(params, "offset", None))
    key = ("timeline", owner_id, filters, page)
    hub = shared_reads(id_limit=TIMELINE_TARGETED_READ_LIMIT)
    return await hub.read(
        key,
        ids=session_ids,
        single_attempt=single_attempt,
        run=lambda ids, single: _read_timeline_for_hub(params, owner_id, ids, single),
    )


def _upsert_data(card: _SharedCard, response: TimelineSessionsListResponse | None, server_now_ms: int) -> str:
    """``json.dumps`` of a session_upsert frame, reusing the card's serialized JSON."""

    data = '{"session": ' + card.session_json + ', "server_now_ms": ' + json.dumps(server_now_ms)
    if response is not None:
        data += ', "total": ' + json.dumps(response.total) + ', "has_real_sessions": ' + json.dumps(response.has_real_sessions)
    return data + "}"


def _with_fanout(delta: dict[str, Any], fanout: dict[str, Any] | None) -> dict[str, Any]:
    """``project_machine_session_delta(..., fanout=fanout)`` from the delta projected without it."""

    if not fanout:
        return delta
    extra = {"fanout_kind": fanout.get("kind"), "server_fanout_at_ms": fanout.get("server_fanout_at_ms")}
    return {**delta, **{key: value for key, value in extra.items() if value is not None}}


def list_live_catalog_sessions(
    *,
    params: TimelineSessionListParams,
    owner_id: int,
) -> SessionsListResponse:
    """Machine-facing flat session list from the same bounded card projection."""

    if params.query is not None:
        raise ValueError("search_requires_archive")
    timeline = list_live_catalog_timeline(params=params, owner_id=owner_id)
    return SessionsListResponse(
        sessions=[card.head for card in timeline.sessions],
        total=timeline.total,
        has_real_sessions=timeline.has_real_sessions,
    )


def project_catalog_sessions_snapshot(snapshot: dict[str, Any]) -> SessionsListResponse:
    timeline = project_catalog_timeline_snapshot(snapshot)
    return SessionsListResponse(
        sessions=[card.head for card in timeline.sessions],
        total=timeline.total,
        has_real_sessions=timeline.has_real_sessions,
    )


def read_live_catalog_session(
    session_id: UUID,
    *,
    owner_id: int,
    include_hidden: bool = True,
) -> tuple[SessionResponse | None, str | None, str]:
    """Read one session shell and its provider alias from one catalog snapshot."""

    if type(owner_id) is not int or owner_id <= 0:
        raise CatalogReadError("canonical_owner_required", "Canonical session detail requires an owner-scoped request.")

    snapshot = shadow_session_state_snapshot(str(session_id), owner_id=owner_id)
    return _project_live_catalog_session_snapshot(snapshot, include_hidden=include_hidden)


def read_live_catalog_sessions(
    session_ids: list[UUID],
    *,
    owner_id: int,
    include_hidden: bool = True,
) -> list[tuple[SessionResponse | None, str | None, str]]:
    """Project a bounded session page from one catalog snapshot."""

    if type(owner_id) is not int or owner_id <= 0:
        raise CatalogReadError("canonical_owner_required", "Canonical session detail requires an owner-scoped request.")

    snapshot = shadow_session_states_snapshot([str(session_id) for session_id in session_ids], owner_id=owner_id)
    commit_seq = str(snapshot.get("commit_seq") or "0")
    observed_at = snapshot.get("observed_at")
    sessions = snapshot.get("sessions")
    if not isinstance(sessions, list) or len(sessions) != len(session_ids) or any(not isinstance(item, dict) for item in sessions):
        raise CatalogReadError("invalid_catalog_snapshot", "Catalog session batch snapshot is incomplete.")
    return [
        _project_live_catalog_session_snapshot(
            {**item, "commit_seq": commit_seq, "observed_at": observed_at},
            include_hidden=include_hidden,
        )
        for item in sessions
    ]


def _project_live_catalog_session_snapshot(
    snapshot: dict[str, Any],
    *,
    include_hidden: bool,
) -> tuple[SessionResponse | None, str | None, str]:
    commit_seq = str(snapshot.get("commit_seq") or "0")
    if snapshot.get("found") is not True:
        return None, None, commit_seq
    observed_at = decode_catalog_datetime(snapshot.get("observed_at"))
    facts = snapshot.get("legacy_facts")
    if not isinstance(observed_at, datetime) or not isinstance(facts, dict):
        raise CatalogReadError(
            "invalid_catalog_snapshot",
            "Catalog session snapshot is incomplete.",
        )
    heads = _bounded_heads(snapshot, surface="detail")
    if not isinstance(heads, list):
        raise CatalogReadError(
            "invalid_catalog_snapshot",
            "Catalog session snapshot is missing reducer fact heads.",
        )
    catalog_facts = facts.get("catalog")
    if (
        not include_hidden
        and isinstance(catalog_facts, dict)
        and (bool(catalog_facts.get("hidden_from_default_timeline")) or bool(catalog_facts.get("user_hidden_from_timeline")))
    ):
        return None, None, commit_seq
    try:
        projected = project_catalog_session_facts(
            facts,
            observed_at=observed_at,
            canonical_heads=heads,
            commit_seq=int(commit_seq),
        )
    except (TypeError, ValueError) as exc:
        raise CatalogReadError(
            "invalid_catalog_snapshot",
            "Catalog session snapshot could not be projected.",
        ) from exc
    record_served_state(projected, surface="detail")
    provider_alias = facts.get("provider_alias")
    provider_session_id = str(provider_alias) if provider_alias else None
    if provider_session_id:
        projected = projected.model_copy(update={"provider_session_id": provider_session_id})
    return projected, provider_session_id, commit_seq


def project_machine_session_delta(
    session: SessionResponse,
    *,
    commit_seq: str | int | None,
    fanout: dict[str, Any] | None = None,
    canonical: bool = False,
) -> dict[str, Any]:
    """Project only the facts an ambient machine client can render."""

    payload: dict[str, Any] = {
        "session_id": session.id,
        "device_id": session.device_id,
        # Identity a client needs to draw a session from another machine,
        # where no local engine row supplies the provider or workspace.
        "provider": getattr(session, "provider", None),
        "project": getattr(session, "project", None),
        "git_branch": getattr(session, "git_branch", None),
        "timeline_title": session.timeline_title,
        "title_state": session.title_state,
        "title_source": session.title_source,
        "runtime_phase": session.runtime_phase,
        "display_phase": session.display_phase,
        "last_activity_at": session.last_activity_at.isoformat() if session.last_activity_at else None,
        "runtime_version": session.runtime_version,
        "commit_seq": str(commit_seq) if commit_seq is not None else None,
        "source": "runtime_host",
    }
    if canonical:
        state = session.session_state
        payload.update(
            {
                "authority": "runtime_host",
                "state_contract_version": state.state_contract_version,
                "presentation_policy_version": state.presentation_policy_version,
                "mode": state.mode,
                "presentation": {
                    "primary": state.presentation.primary.model_dump(mode="json") if state.presentation.primary else None,
                    "signal": state.presentation.signal.model_dump(mode="json"),
                    "access": state.presentation.access.model_dump(mode="json") if state.presentation.access else None,
                },
                "activity": state.activity.model_dump(
                    mode="json",
                    include={"state", "raw_kind", "tool", "source", "observed_at", "valid_until"},
                ),
                "delegation": {
                    "state": state.delegation.state,
                    "count": state.delegation.count,
                    "kinds": state.delegation.kinds,
                    "summary": state.delegation.summary,
                    "observed_at": state.delegation.observed_at.isoformat() if state.delegation.observed_at else None,
                    "valid_until": state.delegation.valid_until.isoformat() if state.delegation.valid_until else None,
                    "items": (
                        [
                            {
                                **item.model_dump(
                                    mode="json",
                                    include={
                                        "id",
                                        "kind",
                                        "status",
                                        "session_id",
                                        "agent_type",
                                        "model",
                                        "is_fork",
                                        "parent_agent_id",
                                        "spawn_depth",
                                        "first_observed_at",
                                        "started_at",
                                        "last_activity_at",
                                        "ended_at",
                                        "user_messages",
                                        "assistant_messages",
                                        "tool_calls",
                                        "native_progress",
                                    },
                                    exclude_none=True,
                                ),
                                **({"description": item.description[:120]} if item.description else {}),
                            }
                            for item in state.delegation.items[:16]
                        ]
                        if state.delegation.items is not None
                        else None
                    ),
                },
                "control": {
                    "ownership": state.control.ownership,
                    "connection": state.control.connection,
                    "control_plane": state.control.control_plane,
                    "actions": {
                        "terminate": state.control.actions.terminate.model_dump(mode="json"),
                        "reattach": state.control.actions.reattach.model_dump(mode="json"),
                    },
                },
                "run": state.run.model_dump(mode="json", include={"id", "lifecycle"}) if state.run else None,
                "pending_interaction": (
                    state.pending_interaction.model_dump(
                        mode="json",
                        include={"id", "kind", "opened_at", "can_respond"},
                    )
                    if state.pending_interaction
                    else None
                ),
            }
        )
    if fanout:
        payload["fanout_kind"] = fanout.get("kind")
        payload["server_fanout_at_ms"] = fanout.get("server_fanout_at_ms")
    return {key: value for key, value in payload.items() if value is not None}


def _machine_session_delta_signature(payload: dict[str, Any]) -> str:
    rendered = {key: value for key, value in payload.items() if key not in {"commit_seq", "fanout_kind", "server_fanout_at_ms"}}
    return json.dumps(rendered, sort_keys=True, separators=(",", ":"))


# How soon a machine stream reads again after a catalog read failed, when no
# new wake asks first. Each attempt is a single bounded catalog call.
MACHINE_STREAM_RETRY_SECONDS = 1.0


async def stream_live_catalog_machine_sessions(
    request,
    *,
    params: TimelineSessionListParams,
    skip_initial_replay: bool,
    owner_id: int,
):
    """Slim, targeted machine session stream; never serializes browser cards.

    Every timeline wake names a session. The stream takes each burst of queued
    wakes at once, keeps one entry per named session, and reads those sessions
    through the timeline's own admission rules for its params, the same read
    its page uses. The read is shared (``_shared_timeline_read``): every list
    stream subscriber with the same owner and filters that asks in the same
    burst gets the same catalog call and the same projected cards, and each
    card's delta is projected once. A session the read does not admit is
    removed if it was sent. A failed read keeps its sessions owed and reads
    them again on the next wake or after ``MACHINE_STREAM_RETRY_SECONDS``. A
    lost wake (pubsub overflow) is answered by one full page comparison.
    """

    bus = get_pubsub()
    sequence = bus.peek_latest_seq(TOPIC_TIMELINE)
    previous: dict[str, str] = {}
    from zerg.services.runtime_admission import runtime_admission

    runtime = runtime_admission()
    yield {
        "event": "connected",
        "data": json.dumps(
            {
                "source": "runtime_host",
                "stream_epoch": bus.stream_epoch,
                "runtime_epoch": runtime.runtime_epoch,
                "admission": runtime.admission,
            }
        ),
    }
    yield {"event": "host_lifecycle", "data": json.dumps(runtime.host_lifecycle())}

    def delta_frame(card: _SharedCard, fanout: dict[str, Any] | None) -> dict[str, Any] | None:
        """The card's delta frame, or None when it matches what was last sent."""
        delta, signature = card.machine_delta
        if previous.get(card.session_id) == signature:
            return None
        previous[card.session_id] = signature
        return {"event": "session_delta", "data": json.dumps(_with_fanout(delta, fanout), sort_keys=True, separators=(",", ":"))}

    def page_frames(shared: _SharedTimelineRead) -> list[dict[str, Any]]:
        """Deltas for every listed session that changed, removes for every one that left."""
        frames: list[dict[str, Any]] = []
        for card in shared.cards:
            frame = delta_frame(card, None)
            if frame is not None:
                frames.append(frame)
        for session_id in sorted(previous.keys() - shared.by_session.keys()):
            previous.pop(session_id, None)
            frames.append({"event": "session_remove", "data": json.dumps({"session_id": session_id, "source": "runtime_host"})})
        return frames

    if not skip_initial_replay:
        while True:
            try:
                shared = await _shared_timeline_read(params, owner_id=owner_id)
                break
            except CatalogReadError:
                # The connected event has already started the response. During
                # Runtime Host startup catalogd can be briefly unavailable;
                # retry the bounded replay in place so the desktop does not
                # amplify startup pressure with a reconnect loop.
                if await request.is_disconnected():
                    return
                await asyncio.sleep(1.0)
        for frame in page_frames(shared):
            yield frame

    with bus.subscribe(TOPIC_TIMELINE, since_seq=sequence) as subscription:
        # Set when a wake was lost (pubsub overflow); cleared by a page read.
        resync_since = None
        # Sessions owed a read: the newest wake naming each (its fanout rides
        # on the frame) and the earliest publish behind it. A read that fails
        # keeps them, and the retry tick reads them again.
        pending: dict[str, dict[str, Any]] = {}
        pending_since: dict[str, Any] = {}
        last_heartbeat = monotonic()
        while not await request.is_disconnected():
            owed = resync_since is not None or bool(pending)
            message = await subscription.next_message(timeout=MACHINE_STREAM_RETRY_SECONDS if owed else 30.0)
            # A burst of wakes is one read: take everything already queued.
            # Only a lifecycle wake needs a frame of its own, in order.
            burst = [message] if message is not None else []
            burst.extend(_drain_queued(subscription))
            if message is None and monotonic() - last_heartbeat >= 30.0:
                yield {
                    "event": "heartbeat",
                    "data": json.dumps({"source": "runtime_host"}),
                }
                last_heartbeat = monotonic()
            for wake in burst:
                payload = wake.payload
                if payload.get("kind") == "runtime_lifecycle":
                    lifecycle = payload.get("host_lifecycle")
                    if isinstance(lifecycle, dict):
                        yield {"event": "host_lifecycle", "data": json.dumps(lifecycle)}
                    if payload.get("drain_complete"):
                        return
                    continue
                session_id = str(payload.get("session_id") or "")
                if not _is_uuid(session_id):
                    continue
                pending[session_id] = payload
                pending_since[session_id] = earliest_publish([wake], pending_since.get(session_id))
            if subscription.take_overflow():
                # A lost wake may have named any session: compare the whole
                # page instead of trusting the queue. The wakes already taken
                # are older than that read, so it answers them too.
                resync_since = resync_since or (monotonic(), _now_ms())
                for published in pending_since.values():
                    if published is not None and published[0] < resync_since[0]:
                        resync_since = published
            if resync_since is not None:
                try:
                    shared = await _shared_timeline_read(params, owner_id=owner_id, single_attempt=True)
                except CatalogReadError:
                    continue  # the next wake or the retry tick reads it again
                published, resync_since = resync_since, None
                pending.clear()
                pending_since.clear()
                for frame in page_frames(shared):
                    yield frame
                    observe_push("machine_sessions", published, session_id=json.loads(frame["data"]).get("session_id"))
                continue
            if not pending:
                continue
            batch = sorted(pending)
            for start in range(0, len(batch), TIMELINE_TARGETED_READ_LIMIT):
                chunk = batch[start : start + TIMELINE_TARGETED_READ_LIMIT]
                try:
                    shared = await _shared_timeline_read(params, owner_id=owner_id, session_ids=chunk, single_attempt=True)
                except CatalogReadError:
                    # A live invalidation is only a hint to refresh sessions.
                    # Catalog saturation must not tear down an already-started
                    # SSE response (a malformed chunked body makes every
                    # client reconnect and read again): keep the ids, and the
                    # next wake or the retry tick reads them.
                    break
                except (TypeError, ValueError):
                    # A snapshot that cannot be projected fails the whole
                    # read. Reading it again would fail the same way, so its
                    # sessions are dropped until their next wake instead of
                    # ending a response that is already streaming.
                    logger.warning("machine_sessions: %d session(s) could not be projected", len(chunk), exc_info=True)
                    for session_id in chunk:
                        pending.pop(session_id, None)
                        pending_since.pop(session_id, None)
                    continue
                for session_id in chunk:
                    fanout = pending.pop(session_id)
                    published = pending_since.pop(session_id, None)
                    card = shared.by_session.get(session_id)
                    if card is None:
                        if previous.pop(session_id, None) is not None:
                            yield {
                                "event": "session_remove",
                                "data": json.dumps({"session_id": session_id, "source": "runtime_host"}),
                            }
                            observe_push("machine_sessions", published, session_id=session_id)
                        continue
                    frame = delta_frame(card, fanout)
                    if frame is None:
                        continue
                    yield frame
                    observe_push("machine_sessions", published, session_id=session_id)


def _now_ms() -> int:
    return int(datetime.now(timezone.utc).timestamp() * 1000)


def _timeline_resume_seq(last_event_id: str | None, *, stream_epoch: str) -> int | None:
    """Read the pubsub cursor out of a reconnecting browser's Last-Event-ID.

    Event ids are ``<stream_epoch>:<seq>``. A cursor from another server
    process is not comparable, so it reads as no cursor at all.
    """

    if not last_event_id:
        return None
    epoch, _, raw_seq = last_event_id.rpartition(":")
    if epoch != stream_epoch or not raw_seq.isdigit():
        return None
    return int(raw_seq)


def _drain_queued(subscription) -> list[Any]:
    drain_messages = getattr(subscription, "drain_nowait_messages", None)
    if drain_messages is not None:
        return list(drain_messages())
    drain = getattr(subscription, "drain_nowait", None)
    if drain is not None:
        drain()
    return []


async def stream_live_catalog_timeline(
    request,
    *,
    params: TimelineSessionListParams,
    skip_initial_replay: bool,
    owner_id: int,
    last_event_id: str | None = None,
):
    """SSE list stream: one card read per changed session, not per page.

    Every timeline wake names the session it changed. The stream re-reads only
    those sessions through the timeline's own admission rules
    (``session_ids``), sends an upsert for each card that changed and a remove
    for each session that no longer belongs. A wake that names no session
    falls back to one full page read. Reads are shared
    (``_shared_timeline_read``): every list stream subscriber with the same
    owner and filters that asks in the same burst gets one catalog call and
    the same projected cards, each dumped and signed once. Writes anywhere in
    the catalog therefore cost one bounded read per filter set, not one per
    subscriber, which is what lets every surface that lists sessions stay
    subscribed.

    Event ids carry ``<stream_epoch>:<pubsub seq>``. A browser that reconnects
    sends the last one back; while this process still buffers the wakes after
    it, the stream replays them, and otherwise it starts with a fresh page.
    """

    bus = get_pubsub()
    stream_epoch = bus.stream_epoch
    resume_seq = _timeline_resume_seq(last_event_id, stream_epoch=stream_epoch)
    resuming = resume_seq is not None and bus.replay_gap(TOPIC_TIMELINE, since_seq=resume_seq, stream_epoch=stream_epoch) is None
    sequence = resume_seq if resuming else bus.peek_latest_seq(TOPIC_TIMELINE)
    cursor = sequence or 0
    # A reconnect that cannot replay has missed changes, so it always gets the
    # page, whatever the original URL asked for.
    replay_page = not skip_initial_replay or (last_event_id is not None and not resuming)
    previous: dict[str, str] = {}
    thread_by_session: dict[str, str] = {}
    pending_ids: set[str] = set()
    # A full read is owed until one succeeds, like the ids below.
    full_read = False
    # Earliest publish among the wakes not yet answered by a frame.
    pending_since = None
    last_heartbeat = monotonic()
    from zerg.services.runtime_admission import runtime_admission

    runtime = runtime_admission()
    yield {
        "event": "connected",
        "data": json.dumps(
            {
                "message": "Timeline session stream connected",
                "stream_epoch": stream_epoch,
                "runtime_epoch": runtime.runtime_epoch,
                "admission": runtime.admission,
                "server_now_ms": _now_ms(),
            }
        ),
    }
    yield {"event": "host_lifecycle", "data": json.dumps(runtime.host_lifecycle())}

    def event_id() -> str:
        return f"{stream_epoch}:{cursor}"

    # Frames carry the server's wall clock at write, so a client can time
    # server write -> paint (timeline_paint_seconds) with its connect-time skew.
    def upsert(card: _SharedCard, response: TimelineSessionsListResponse | None) -> dict[str, Any]:
        return {"event": "session_upsert", "id": event_id(), "data": _upsert_data(card, response, _now_ms())}

    def remove(thread_id: str, response: TimelineSessionsListResponse | None, session_id: str | None = None) -> dict[str, Any]:
        data: dict[str, Any] = {"thread_id": thread_id, "server_now_ms": _now_ms()}
        if session_id:
            data["session_id"] = session_id
        if response is not None:
            data["total"] = response.total
            data["has_real_sessions"] = response.has_real_sessions
        return {"event": "session_remove", "id": event_id(), "data": json.dumps(data)}

    def session_of_thread(thread_id: str) -> str | None:
        return next((sid for sid, tid in thread_by_session.items() if tid == thread_id), None)

    def remember(shared: _SharedCard) -> bool:
        """Record the card; True when it differs from what was last sent."""
        signature = shared.timeline_signature
        thread_id = shared.card.thread_id
        thread_by_session[shared.session_id] = thread_id
        if previous.get(thread_id) == signature:
            return False
        previous[thread_id] = signature
        return True

    subscribed_at = monotonic()
    with bus.subscribe(TOPIC_TIMELINE, since_seq=sequence) as subscription:
        if not resuming:
            # The first page either seeds the signatures behind an already
            # rendered browser snapshot or is the stream's initial replay.
            while True:
                try:
                    shared = await _shared_timeline_read(params, owner_id=owner_id)
                    break
                except CatalogReadError:
                    # Headers and the connected event have already been sent. A
                    # transiently full catalog lane must keep this response valid
                    # and retry in place, rather than creating a browser reconnect
                    # loop that adds more timeline reads to the saturated lane.
                    if await request.is_disconnected():
                        return
                    await asyncio.sleep(1.0)
            for card in shared.cards:
                remember(card)
                if replay_page:
                    yield upsert(card, shared.response)

        while not await request.is_disconnected():
            message = await subscription.next_message(timeout=5.0)
            if message is None:
                now = monotonic()
                if now - last_heartbeat >= 30.0:
                    yield {
                        "event": "heartbeat",
                        "id": event_id(),
                        "data": json.dumps({"timestamp": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")}),
                    }
                    last_heartbeat = now
                continue

            # A burst of writes is one refresh: drain what is already queued.
            for queued in [message, *_drain_queued(subscription)]:
                cursor = max(cursor, int(getattr(queued, "seq", 0) or 0))
                payload = queued.payload
                if payload.get("kind") == "runtime_lifecycle":
                    lifecycle = payload.get("host_lifecycle")
                    if isinstance(lifecycle, dict):
                        yield {"event": "host_lifecycle", "data": json.dumps(lifecycle)}
                    if payload.get("drain_complete"):
                        return
                    continue
                pending_since = earliest_publish([queued], pending_since)
                session_id = payload.get("session_id")
                if isinstance(session_id, str) and session_id:
                    pending_ids.add(session_id)
                    parent_session_id = payload.get("parent_session_id")
                    if isinstance(parent_session_id, str) and parent_session_id:
                        pending_ids.add(parent_session_id)
                else:
                    full_read = True
            if subscription.take_overflow():
                # A dropped wake named a session nobody will re-read: only a
                # full page read is sure to show it.
                full_read = True
                pending_since = pending_since or (monotonic(), _now_ms())
            if not full_read and not pending_ids:
                continue

            if not full_read:
                # catalogd reads at most 200 ids at once; the rest wait one wake.
                pending_ids = {value for value in pending_ids if _is_uuid(value)}
                batch = sorted(pending_ids)[:TIMELINE_TARGETED_READ_LIMIT]
                if not batch:
                    continue
                try:
                    shared = await _shared_timeline_read(params, owner_id=owner_id, session_ids=batch)
                except CatalogReadError:
                    # Keep the ids: the next wake retries them along with its own.
                    continue
                pending_ids.difference_update(batch)
                published = pending_since
                if not pending_ids:
                    pending_since = None
                # The shared read may name sessions other subscribers asked for;
                # this stream answers only its own, in the read's order.
                wanted = set(batch)
                cards = [card for card in shared.cards if card.session_id in wanted]
                admitted = {card.session_id for card in cards}
                joined = any(card.card.thread_id not in previous for card in cards)
                left = any(session_id not in admitted and thread_by_session.get(session_id) in previous for session_id in batch)
                if not (joined or left):
                    for card in cards:
                        if remember(card):
                            yield upsert(card, None)
                            observe_push("timeline", published, session_id=card.session_id, subscribed_at=subscribed_at)
                    continue
                # A session joined or left the list. A targeted read counts only
                # the sessions it read, so its frames carry no page total, and a
                # client that kept the old total showed "Showing 5 of 4
                # sessions" (2026-12-09). The page read below sends the change
                # with the real total.
                full_read = True
                pending_since = published or pending_since

            try:
                shared = await _shared_timeline_read(params, owner_id=owner_id)
            except CatalogReadError:
                # The next wake retries this authoritative snapshot.
                continue
            full_read = False
            pending_ids.clear()
            published, pending_since = pending_since, None
            response = shared.response
            current = {card.card.thread_id for card in shared.cards}
            for thread_id in sorted(previous.keys() - current):
                previous.pop(thread_id, None)
                removed_session = session_of_thread(thread_id)
                yield remove(thread_id, response, removed_session)
                observe_push("timeline", published, session_id=removed_session, subscribed_at=subscribed_at)
            for card in shared.cards:
                if remember(card):
                    yield upsert(card, response)
                    observe_push("timeline", published, session_id=card.session_id, subscribed_at=subscribed_at)


def _is_uuid(value: str) -> bool:
    try:
        return str(UUID(value)) == value
    except ValueError:
        return False
