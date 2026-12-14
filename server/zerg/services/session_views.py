"""Session response models and builders.

Shared data layer for converting ORM session/event objects into API response
models.  Both the ``agents`` and ``timeline`` router families import from here
— no router should ever import response models from another router.
"""

from __future__ import annotations

import json
import logging
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from enum import Enum
from types import SimpleNamespace
from typing import Any
from typing import Dict
from typing import List
from typing import Literal
from typing import Optional
from uuid import UUID

from pydantic import BaseModel
from pydantic import ConfigDict
from pydantic import Field
from pydantic import PrivateAttr
from pydantic import model_serializer
from pydantic import model_validator

from zerg.generated.provider_brands import provider_display_name
from zerg.models.agents import AgentEvent
from zerg.models.agents import AgentSession
from zerg.models.live_store import LiveLaunchReadiness
from zerg.services.agents.kernel_capabilities import KernelSessionCapabilities
from zerg.services.input_attachments_support import attachments_supported
from zerg.services.live_launch_readiness import LiveLaunchReadinessView
from zerg.services.live_launch_readiness import project_live_launch_readiness
from zerg.services.provisional_events import TranscriptPreview
from zerg.services.send_affordance import OFFLINE_HOST_STATES
from zerg.services.send_affordance import SendDisabledReason
from zerg.services.send_affordance import project_send_affordance
from zerg.services.session_capabilities import build_session_capability_display
from zerg.services.session_launch_lifecycle import ExecutionLifetime
from zerg.services.session_launch_lifecycle import LaunchLifecycle
from zerg.services.session_liveness_facts import build_session_liveness_facts
from zerg.services.session_runtime import EXPLICIT_CLOSED_TERMINAL_STATES
from zerg.services.session_runtime_display import ActivityRecency
from zerg.services.session_runtime_display import ControlPath
from zerg.services.session_runtime_display import HostState
from zerg.services.session_runtime_display import Lifecycle
from zerg.services.session_runtime_display import PresenceState
from zerg.services.session_runtime_display import SignalTier
from zerg.services.session_runtime_display import TerminalReason
from zerg.services.session_runtime_display import Tone
from zerg.services.session_runtime_display import TruthTier
from zerg.services.session_state_contract import STEERABLE_ACTIVITY_STATES
from zerg.services.session_state_contract import SessionStateFacts
from zerg.services.session_state_contract import build_session_state_facts
from zerg.services.tool_presentation import call_text_for
from zerg.services.tool_presentation import tool_display_label
from zerg.utils.time import UTCBaseModel
from zerg.utils.time import normalize_utc

logger = logging.getLogger(__name__)
_LAUNCH_ATTEMPT_MISSING = object()

PROVISIONAL_TRANSCRIPT_PARTIAL_FRESHNESS = timedelta(minutes=2)
PROVISIONAL_TRANSCRIPT_COMPLETE_FRESHNESS = timedelta(minutes=10)
MOBILE_TOOL_OUTPUT_MAX_CHARS = 2000
DROPPED_TOOL_AGE = timedelta(hours=1)
_CODEX_TURN_ABORTED_PREFIX = "<turn_aborted>"
_CODEX_TURN_INTERRUPTED_TEXT = "User interrupted the turn"

# ---------------------------------------------------------------------------
# Coercion helpers
# ---------------------------------------------------------------------------


def _json_obj(raw: str | None) -> dict[str, Any] | None:
    if not raw:
        return None
    try:
        value = json.loads(raw)
    except json.JSONDecodeError:
        return None
    return value if isinstance(value, dict) else None


def build_session_capabilities_response(
    session: AgentSession | None = None,
    *,
    capability_flags=None,
    session_state: SessionStateFacts,
    kernel_capabilities: KernelSessionCapabilities | None = None,
    launch_lifecycle: LaunchLifecycle | None = None,
    session_mode: str | None = None,
) -> SessionCapabilitiesResponse:
    if capability_flags is None:
        raise RuntimeError("capability_flags is required; the kernel adapter must build them")
    host_label = None
    if session is not None:
        host_label = str(getattr(session, "device_name", "") or "").strip() or str(getattr(session, "device_id", "") or "").strip() or None
    lifecycle = session_state.disposition.state
    host_state = session_state.host.state
    capability_display = build_session_capability_display(
        capability_flags,
        host_label=host_label,
        lifecycle=lifecycle,
        host_state=host_state,
    )
    host_state_norm = (host_state or "").strip().lower()
    runtime_offline = host_state_norm in OFFLINE_HOST_STATES
    lifecycle_closed = lifecycle == "closed"
    control_available = not runtime_offline and not lifecycle_closed
    effective_live_control = bool(capability_flags.live_control_available) and control_available
    effective_reply = bool(capability_flags.reply_to_live_session_available) and control_available
    effective_queue = bool(capability_flags.can_follow_up) and control_available
    effective_steer = bool(capability_flags.can_steer_active_turn) and control_available
    effective_host_reattach = bool(capability_flags.host_reattach_available) and not lifecycle_closed
    input_presentation = project_send_affordance(
        capability_flags,
        read_only_reason=capability_display.detail,
        provider_label=_provider_label(session),
        host_label=host_label,
        session_mode=session_mode,
        lifecycle=lifecycle,
        is_executing=session_state.activity.state in STEERABLE_ACTIVITY_STATES,
        host_state=host_state,
        can_start_turn=bool(kernel_capabilities.can_start_turn) if kernel_capabilities is not None else False,
        start_turn_blocked_by=(kernel_capabilities.start_turn_blocked_by if kernel_capabilities is not None else None),
    )
    launch_state = launch_lifecycle.state if launch_lifecycle is not None else None
    launch_failed = launch_state in {"launch_failed", "launch_orphaned"}
    display_label = "Launch failed" if launch_failed else capability_display.label
    display_detail = (
        launch_lifecycle.error_message or "The session did not start."
        if launch_failed and launch_lifecycle is not None
        else capability_display.detail
    )
    display_tone = "accent" if launch_failed else capability_display.tone
    composer_enabled = False if launch_failed else input_presentation.composer_enabled
    composer_disabled_reason = "Launch failed." if launch_failed else input_presentation.composer_disabled_reason
    send_disabled_reason = "read_only" if launch_failed else input_presentation.send_disabled_reason
    console_send = input_presentation.input_mode == "console"
    machine_online = True if host_state_norm == "online" else False if host_state_norm in {"offline", "stale", "lost"} else None
    return SessionCapabilitiesResponse(
        live_control_available=False if launch_failed else effective_live_control,
        host_reattach_available=effective_host_reattach,
        reply_to_live_session_available=False if launch_failed else effective_reply,
        can_follow_up=False if launch_failed else effective_queue,
        can_steer_active_turn=False if launch_failed else effective_steer,
        display_label=display_label,
        display_detail=display_detail,
        display_tone=display_tone,
        input_mode=input_presentation.input_mode,
        default_input_intent=input_presentation.default_input_intent,
        composer_enabled=composer_enabled,
        composer_placeholder=input_presentation.composer_placeholder,
        target_machine_name=host_label if session_mode in {"helm", "console"} or composer_enabled else None,
        target_machine_online=machine_online if session_mode in {"helm", "console"} or composer_enabled else None,
        continuation_escalates_approval=_continuation_escalates_approval(
            session=session,
            session_state=session_state,
            console_send=console_send,
            send_available=composer_enabled,
        ),
        composer_disabled_reason=composer_disabled_reason,
        send_disabled_reason=send_disabled_reason,
        control_label=(kernel_capabilities.control_label if kernel_capabilities is not None else None),
        observe_only=(kernel_capabilities.observe_only if kernel_capabilities is not None else False),
        search_only=(kernel_capabilities.search_only if kernel_capabilities is not None else False),
        staleness_reason=(kernel_capabilities.staleness_reason if kernel_capabilities is not None else None),
        can_send_input=(bool(kernel_capabilities.can_send_input) and control_available if kernel_capabilities is not None else False),
        can_interrupt=(bool(kernel_capabilities.can_interrupt) and control_available if kernel_capabilities is not None else False),
        can_terminate=(bool(kernel_capabilities.can_terminate) and control_available if kernel_capabilities is not None else False),
        can_tail_output=(kernel_capabilities.can_tail_output if kernel_capabilities is not None else False),
        can_resume=(bool(kernel_capabilities.can_resume) and not lifecycle_closed if kernel_capabilities is not None else False),
        turn_state=(kernel_capabilities.turn_state if kernel_capabilities is not None else "idle"),
        can_start_turn=(bool(kernel_capabilities.can_start_turn) if kernel_capabilities is not None else False),
        start_turn_blocked_by=(kernel_capabilities.start_turn_blocked_by if kernel_capabilities is not None else None),
        can_interrupt_active_turn=(bool(kernel_capabilities.can_interrupt_active_turn) if kernel_capabilities is not None else False),
        attach_images=_attach_images_capability(
            provider=str(getattr(session, "provider", "") or ""),
            input_mode=input_presentation.input_mode,
            composer_enabled=composer_enabled,
        ),
    )


def _attach_images_capability(
    *,
    provider: str,
    input_mode: str,
    composer_enabled: bool,
) -> bool:
    """True when this session can accept image attachments right now.

    Derived directly from the resolved send affordance (`input_mode`), so photo
    availability, placeholder, and send routing share one predicate.
    """
    if not composer_enabled:
        return False
    mode = "console" if input_mode == "console" else "helm" if input_mode == "live" else ""
    if not mode:
        return False
    return attachments_supported(provider, mode)


def _provider_label(session: AgentSession | None) -> str | None:
    provider = str(getattr(session, "provider", "") or "").strip()
    if not provider:
        return None
    return provider_display_name(provider)


def build_session_timeline_card_response(*, session_state: SessionStateFacts) -> TimelineCardPresentationResponse:
    """Derive the timeline card from the served session state's presentation."""
    primary = session_state.presentation.primary
    status = TimelineStatusPresentationResponse(
        label=primary.label if primary is not None else "Activity unknown",
        tone=primary.tone if primary is not None else "inactive",
        seen_at=primary.observed_at if primary is not None else None,
        seen_at_prefix="Closed" if primary is not None and primary.key == "closed" else "Updated",
    )
    return TimelineCardPresentationResponse(
        ownership=TimelineBadgePresentationResponse(
            label="Managed" if session_state.control.ownership == "owned" else "Unmanaged",
            tone="neutral",
        ),
        status=status,
        border_tone=status.tone,
    )


def build_compat_runtime_display_response(
    *,
    session_state: SessionStateFacts,
    pause_request: dict[str, Any] | None,
    now: datetime,
) -> SessionRuntimeDisplayResponse:
    """Project deprecated display aliases from canonical facts only."""

    primary = session_state.presentation.primary
    activity = session_state.activity
    primary_key = primary.key if primary is not None else ""
    state_map = {
        "thinking": PresenceState.THINKING,
        "executing": PresenceState.RUNNING,
        "idle": PresenceState.IDLE,
        "blocked": PresenceState.BLOCKED,
        "stalled": PresenceState.STALLED,
        "needs_answer": PresenceState.NEEDS_USER,
        "needs_approval": PresenceState.NEEDS_USER,
    }
    tone_map = {
        "thinking": Tone.THINKING,
        "executing": Tone.RUNNING,
        "idle": Tone.IDLE,
        "blocked": Tone.BLOCKED,
        "stalled": Tone.STALLED,
        "needs_answer": Tone.BLOCKED,
        "needs_approval": Tone.BLOCKED,
        "closed": Tone.CLOSED,
        "ended": Tone.CLOSED,
        "starting": Tone.ACTIVE,
    }
    state = state_map.get(primary_key)
    closed = session_state.disposition.state == "closed"
    valid_until = normalize_utc(activity.valid_until)
    activity_current = valid_until is None or valid_until > now
    has_activity = activity.state != "unknown" and activity_current
    host_state = HostState(session_state.host.state)
    terminal_reason = None
    if closed and session_state.disposition.close_reason in {item.value for item in TerminalReason}:
        terminal_reason = TerminalReason(session_state.disposition.close_reason)
    pause_projection = None
    if pause_request is not None:
        try:
            pause_projection = SessionPauseRequestProjectionResponse.model_validate(pause_request)
        except ValueError:
            pause_projection = None
    return SessionRuntimeDisplayResponse(
        truth_tier=(
            TruthTier.MANAGED_LOCAL
            if has_activity and session_state.mode == "helm"
            else TruthTier.FRESH
            if has_activity
            else TruthTier.NONE
        ),
        signal_tier=SignalTier.PHASE_SIGNAL if has_activity else SignalTier.NONE,
        state=state,
        tone=tone_map.get(primary_key, Tone.INACTIVE),
        headline=primary.label if primary is not None else "Inactive",
        detail=(
            (pause_projection.summary or pause_projection.title)
            if pause_projection is not None
            else "Waiting for next prompt"
            if primary_key == "idle"
            else None
        ),
        phase_label=primary.label if primary is not None else "Inactive",
        compact_tool_label=tool_display_label(activity.tool),
        is_live=activity.state in STEERABLE_ACTIVITY_STATES and activity_current,
        is_executing=activity.state in STEERABLE_ACTIVITY_STATES and activity_current,
        needs_attention=session_state.has_answerable_pending_interaction,
        is_idle=closed or activity.state == "quiescent",
        is_stalled=activity.state == "stalled",
        is_managed_local_truth=session_state.mode == "helm",
        has_signal=primary is not None,
        control_path=(ControlPath.MANAGED if session_state.control.ownership == "owned" else ControlPath.UNMANAGED),
        activity_recency=ActivityRecency.LIVE if has_activity else ActivityRecency.NONE,
        lifecycle=Lifecycle.CLOSED if closed else Lifecycle.OPEN,
        host_state=host_state,
        terminal_reason=terminal_reason,
        pause_request=pause_projection,
    )


def _control_unavailable_sentence(session_state: SessionStateFacts) -> str:
    """Say which blocker is in the way, not a reconnect that may not be the issue.

    The old single sentence — "Control is unavailable until the host
    reconnects." — was emitted for every unavailable state, including Console
    sessions whose machine was connected throughout and simply advertised no
    turn adapter, and Helm sessions that only needed a reattach.
    """

    actions = session_state.control.actions
    # An ended Helm run is not a control fault. Ending the run clears the
    # durable run id, which rejects every run-bound control head by design, so
    # the served control facts read owned/unknown and this used to answer
    # "Longhouse can't confirm the control link to this session right now" —
    # a lease diagnostic, shown as a fault, for the ordinary act of exiting a
    # terminal. Say what actually happened and let Resume carry the next step.
    #
    # An unreachable machine still outranks it: that is the fact the user has
    # to act on, and it is why Resume is unavailable. Everything below —
    # reattach, lease connection state — is about a run that is still going,
    # so an ended run answers before all of it.
    # Closed dominates everything below: the primary label already says Closed,
    # and the access label is dropped for the same reason. Saying "run ended"
    # or naming a lease here describes a session that is simply over.
    if session_state.disposition.state == "closed":
        return "This session is closed."
    run_ended = session_state.mode == "helm" and session_state.run is not None and session_state.run.lifecycle == "ended"
    if run_ended and session_state.host.state not in {"offline", "stale"}:
        if actions.resume.state == "available":
            return "This session's run has ended. Resume it to keep going."
        return "This session's run has ended."
    if session_state.mode in {"console", "shadow"}:
        reason = actions.start_turn.reason
        if reason == "native_thread_ambiguous":
            return "Several sessions point to this conversation. Longhouse can’t tell which one to continue."
        if reason == "execution_owner_conflict":
            return "Longhouse can’t confirm exclusive access to this conversation. Close the original terminal session before sending."
        if session_state.mode == "shadow" and reason == "native_thread_missing":
            return "Longhouse needs the original conversation ID and any required session file to continue this import."
        if reason == "machine_offline":
            return "The machine running this session is offline. Sending resumes when it reconnects."
        if reason == "adapter_unavailable":
            return "This session's machine isn't accepting new turns."
        if reason == "execution_target_missing":
            return "Longhouse has no machine and folder recorded to run this in."
        if reason == "native_thread_missing":
            return "Longhouse has no native conversation ID recorded to resume this session."
        return "Longhouse cannot start a new turn on this session right now."
    # Machine reachability before reattach. Reattach eligibility is projected
    # from a durable connection row that never consults host state, so an
    # offline machine could otherwise be told to reattach to something it cannot
    # reach. iOS `controlBlock` orders it this way; the two must agree, or the
    # dock and the composer describe the same session differently.
    if session_state.host.state in {"offline", "stale"}:
        return "The machine running this session is offline. Sending resumes when it reconnects."
    if actions.reattach.state == "available":
        return "Longhouse isn't attached to this session. Reattach to steer it from here."
    if session_state.control.connection == "degraded":
        return "Longhouse's control link to this session stopped answering."
    if session_state.control.connection == "disconnected":
        return "Longhouse's control path to this session is closed."
    return "Longhouse can't confirm the control link to this session right now."


def _continuation_escalates_approval(
    *,
    session: Any | None = None,
    permission_mode: str | None = None,
    permission_mode_source: str | None = None,
    session_state: SessionStateFacts,
    console_send: bool,
    send_available: bool,
) -> bool:
    """True when sending transitions an ended terminal run into higher headless permissions."""

    if not (send_available and console_send and session_state.mode in {"helm", "shadow"}):
        return False
    mode = permission_mode if permission_mode is not None else getattr(session, "permission_mode", None)
    source = permission_mode_source if permission_mode_source is not None else getattr(session, "permission_mode_source", None)
    return not (str(mode or "").strip().lower() == "bypass" and bool(str(source or "").strip()))


def project_compat_capabilities_from_state(
    capabilities: SessionCapabilitiesResponse,
    session_state: SessionStateFacts,
    *,
    provider: str | None = None,
    host_label: str | None = None,
    machine_online: bool | None = None,
    permission_mode: str | None = None,
    permission_mode_source: str | None = None,
) -> SessionCapabilitiesResponse:
    """Keep old capability aliases read-only and derived from action facts."""

    from zerg.services.console_turns import console_provider_supports_steer

    actions = session_state.control.actions
    access = session_state.presentation.access
    access_key = access.key if access is not None else None
    console = session_state.mode == "console"
    launch = session_state.launch
    launch_blocked = launch is not None and launch.state in {"pending", "dispatched", "failed", "abandoned"}
    live_send_available = actions.send_input.state == "available"
    start_turn_available = actions.start_turn.state == "available"
    console_send = console or (not live_send_available and start_turn_available)
    send_available = start_turn_available if console else (live_send_available or start_turn_available)
    if launch_blocked or session_state.disposition.state == "closed":
        send_available = False
    shadow_import = session_state.mode == "shadow" and actions.start_turn.reason in {
        "machine_offline",
        "execution_target_missing",
        "adapter_unavailable",
        "native_thread_missing",
        "execution_owner_conflict",
        "native_thread_ambiguous",
    }
    start_turn_blocked_by = capabilities.start_turn_blocked_by
    if (
        console or (session_state.mode == "helm" and session_state.run is not None and session_state.run.lifecycle == "ended")
    ) and not start_turn_available:
        candidate = actions.start_turn.reason
        start_turn_blocked_by = (
            candidate
            if candidate
            in {"session_closed", "machine_offline", "adapter_unavailable", "execution_target_missing", "native_thread_missing"}
            else "adapter_unavailable"
        )
    reattach_available = actions.reattach.state == "available"
    owned = session_state.control.ownership == "owned"
    closed = session_state.disposition.state == "closed"
    # A blocked Console turn is a control-unavailable state even when the
    # machine channel is connected — `execution_target_missing` is exactly that
    # — and must reach the typed explanation rather than the generic
    # "cannot accept typed input" line meant for a read-only Helm path.
    control_offline = owned and (session_state.control.connection != "connected" or (console and not start_turn_available))
    disabled_reason: SendDisabledReason | None
    if send_available:
        disabled_reason = None
    elif closed:
        disabled_reason = "session_closed"
    elif control_offline:
        disabled_reason = "control_offline"
    elif owned:
        disabled_reason = "input_not_supported"
    else:
        disabled_reason = "read_only"
    # Closed outranks a launch that never landed, as it does in
    # `_control_unavailable_sentence`; clients render this sentence verbatim.
    composer_disabled_reason = (
        None
        if send_available
        else "This session is closed."
        if closed
        else capabilities.composer_disabled_reason
        if launch_blocked and capabilities.composer_disabled_reason
        else _control_unavailable_sentence(session_state)
        if control_offline or shadow_import
        else "This control path cannot accept typed input."
        if owned
        else "This imported session is searchable, but Longhouse cannot steer it."
    )
    compatibility_label = access.label if access is not None else "Read only"
    primary = session_state.presentation.primary
    if launch_blocked and primary is not None:
        compatibility_label = primary.label
    elif access is None and primary is not None and primary.key in {"starting", "launch_failed", "ended"}:
        compatibility_label = primary.label
    if console_send and send_available:
        compatibility_label = "Send"
    resolved_input_mode = (
        "console" if console_send and send_available else "live" if send_available else "offline" if control_offline else "read_only"
    )
    resolved_target_machine = (host_label or "").strip() or capabilities.target_machine_name
    if machine_online is not None:
        resolved_machine_online: bool | None = bool(machine_online)
    elif session_state.host.state == "online":
        resolved_machine_online = True
    elif session_state.host.state in {"offline", "stale", "lost"}:
        resolved_machine_online = False
    else:
        resolved_machine_online = capabilities.target_machine_online
    resolved_escalates = (
        _continuation_escalates_approval(
            permission_mode=permission_mode,
            permission_mode_source=permission_mode_source,
            session_state=session_state,
            console_send=console_send,
            send_available=send_available,
        )
        if (permission_mode is not None or permission_mode_source is not None or not capabilities.continuation_escalates_approval)
        else (capabilities.continuation_escalates_approval and send_available and console_send and not console)
    )
    return capabilities.model_copy(
        update={
            "live_control_available": False if console_send else send_available,
            "host_reattach_available": reattach_available,
            "reply_to_live_session_available": send_available,
            "can_follow_up": send_available,
            # A Console turn is steerable only through its provider's Console
            # steer adapter; offering it otherwise ends in a refusal.
            # Steerable while a turn is running, which includes the model
            # thinking: `thinking` is the most common phase of a turn, and this
            # used to demand `executing` (a tool in flight), so the phone's
            # composer read "Steer this turn" while offering only a queue. The
            # phase set is the one the router gates a steer on.
            "can_steer_active_turn": (
                send_available
                and session_state.activity.state in STEERABLE_ACTIVITY_STATES
                and (console_provider_supports_steer(provider) if console_send else capabilities.can_steer_active_turn)
            ),
            "display_label": compatibility_label,
            "display_detail": (
                "Messages start or queue a turn on the selected machine."
                if console_send and send_available
                else capabilities.display_detail
            ),
            "display_tone": (
                primary.tone
                if launch_blocked and primary is not None
                else "success"
                if console_send and send_available
                else access.tone
                if access is not None
                else "neutral"
            ),
            "input_mode": resolved_input_mode,
            "default_input_intent": "auto" if send_available else "none",
            "composer_enabled": send_available,
            "composer_placeholder": "Continue in Console" if console_send and not console else capabilities.composer_placeholder,
            "target_machine_name": resolved_target_machine if owned or send_available else None,
            "target_machine_online": resolved_machine_online if owned or send_available else None,
            "continuation_escalates_approval": resolved_escalates,
            "composer_disabled_reason": composer_disabled_reason,
            "send_disabled_reason": capabilities.send_disabled_reason if launch_blocked else disabled_reason,
            "control_label": (
                "console"
                if console_send
                else "live"
                if access_key == "live_control"
                else "reattach"
                if access_key == "reattach"
                else "search-only"
                if access_key == "observe_only"
                else "imported"
            ),
            "observe_only": access_key == "observe_only",
            "search_only": access_key == "search_only",
            "can_send_input": send_available,
            "can_start_turn": start_turn_available and not launch_blocked and not closed,
            "start_turn_blocked_by": (
                "session_closed" if console and session_state.disposition.state == "closed" else start_turn_blocked_by
            ),
            "can_interrupt": actions.interrupt.state == "available",
            "can_terminate": actions.terminate.state == "available",
            "can_tail_output": session_state.transcript.live_observation,
            "can_resume": actions.resume.state == "available" or reattach_available,
            "staleness_reason": (
                capabilities.staleness_reason
                if launch_blocked
                else None
                if send_available
                else actions.start_turn.reason
                if console
                else actions.send_input.reason
            ),
            "can_interrupt_active_turn": actions.interrupt.state == "available",
            "attach_images": _attach_images_capability(
                provider=str(provider or ""),
                input_mode=resolved_input_mode,
                composer_enabled=send_available,
            ),
        }
    )


# ---------------------------------------------------------------------------
# Response models
# ---------------------------------------------------------------------------


class SessionControlResponse(BaseModel):
    device_id: Optional[str] = Field(None, description="Machine that holds the session's live control connection")
    attach_command: Optional[str] = Field(None, description="Local reattach command for managed-local sessions")


class SessionCapabilitiesResponse(BaseModel):
    live_control_available: bool = Field(False, description="True when Longhouse can inject into the live session now")
    host_reattach_available: bool = Field(False, description="True when this session can be resumed from its host terminal")
    reply_to_live_session_available: bool = Field(
        False,
        description="True when operator flows may send a direct reply into the live session",
    )
    can_follow_up: bool = Field(
        False,
        description="True when the user can send a follow-up that waits for the running turn to end",
    )
    can_steer_active_turn: bool = Field(
        False,
        description="True when mid-turn steer is likely to land; the active turn may still end before the call arrives",
    )
    display_label: str = Field("Read only", description="User-facing capability label")
    display_detail: str = Field(
        "This imported session is searchable, but Longhouse cannot steer it.",
        description="User-facing capability explanation",
    )
    display_tone: str = Field("neutral", description="Stable capability tone for clients")
    input_mode: Literal["live", "console", "offline", "read_only"] = Field(
        "read_only",
        description="Canonical input/composer availability state for clients",
    )
    default_input_intent: Literal["auto", "steer", "follow_up", "none"] = Field(
        "none",
        description=(
            "What the primary Send does right now: steer the running turn, wait for it to end (follow_up, only when "
            "the provider cannot steer), or start a turn (auto). Clients still post auto; the server decides on arrival."
        ),
    )
    composer_enabled: bool = Field(False, description="True when clients should render an enabled composer")
    composer_placeholder: str = Field("Type a message...", description="Default composer placeholder text")
    target_machine_name: Optional[str] = Field(
        None,
        description="Friendly name of the machine that executes turns for this session.",
    )
    target_machine_online: Optional[bool] = Field(
        None,
        description="Live reachability of the target machine when known.",
    )
    continuation_escalates_approval: bool = Field(
        False,
        description="True when continuing from the app moves an ended terminal run into headless auto-approve with broader permissions.",
    )
    composer_disabled_reason: Optional[str] = Field(None, description="User-facing reason the composer is disabled")
    send_disabled_reason: Optional[SendDisabledReason] = Field(
        None,
        description="Stable reason code when the primary send action is disabled",
    )
    control_label: Optional[Literal["live", "console", "reattach", "search-only", "imported"]] = Field(
        None,
        description="Kernel-projected control bucket for this session",
    )
    observe_only: bool = Field(
        False,
        description="True when Longhouse can read transcript output but cannot steer this session",
    )
    search_only: bool = Field(
        False,
        description="True when this session is an imported transcript with no active control plane",
    )
    staleness_reason: Optional[str] = Field(
        None,
        description=("When live_control_available is False, why: e.g. no_run, connection_released, process_ended, imported_only"),
    )
    can_send_input: bool = Field(False, description="Kernel: connection grants send-input capability and is currently live")
    can_interrupt: bool = Field(False, description="Kernel: connection grants interrupt capability and is currently live")
    can_terminate: bool = Field(False, description="Kernel: connection grants terminate capability and is currently live")
    can_tail_output: bool = Field(False, description="Kernel: connection grants output tailing capability")
    can_resume: bool = Field(False, description="Kernel: connection can be resumed (live or reattach)")
    turn_state: Literal["idle", "queued", "starting", "active", "draining"] = Field(
        "idle",
        description="Durable Console turn state; independent of provider process identity",
    )
    can_start_turn: bool = Field(False, description="True when Console can accept a normal message now")
    start_turn_blocked_by: Optional[Literal["session_closed", "machine_offline", "adapter_unavailable", "execution_target_missing"]] = (
        Field(None, description="Stable reason Console cannot accept a normal message")
    )
    can_interrupt_active_turn: bool = Field(False, description="True when the active Console turn can be interrupted")
    attach_images: bool = Field(
        False,
        description="True when this session's provider and mode accept image attachments on input",
    )


class SessionPauseQuestionOptionResponse(BaseModel):
    label: str = Field(..., description="User-facing option label")
    description: Optional[str] = Field(None, description="Optional explanatory text for the option")
    value: Optional[str] = Field(None, description="Provider-native option value when distinct from label")


class SessionPauseQuestionResponse(BaseModel):
    id: str = Field(..., description="Stable question identifier")
    header: Optional[str] = Field(None, description="Short question header")
    question: str = Field(..., description="Question text")
    multi_select: bool = Field(False, description="True when multiple options may be selected")
    options: list[SessionPauseQuestionOptionResponse] = Field(default_factory=list, description="Provider-native answer options")


class SessionPauseRequestProjectionResponse(UTCBaseModel):
    id: str = Field(..., description="Pause request UUID")
    session_id: str = Field(..., description="Session UUID")
    runtime_key: str = Field(..., description="Runtime key that emitted this request")
    kind: Literal["structured_question", "permission_prompt", "plan_approval"] = Field(..., description="Pause request kind")
    status: Literal["pending", "resolved", "rejected", "failed", "expired"] = Field(..., description="Pause lifecycle status")
    provider: str = Field(..., description="Provider that emitted the request")
    can_respond: bool = Field(..., description="True when Longhouse can answer through a provider-native path")
    title: Optional[str] = Field(None, description="Short title for the request")
    summary: Optional[str] = Field(None, description="Short user-facing detail for the request")
    tool_name: Optional[str] = Field(None, description="Provider tool/dialog name when known")
    questions: list[SessionPauseQuestionResponse] = Field(default_factory=list, description="Structured questions to render")
    occurred_at: Optional[datetime] = Field(None, description="When the provider emitted the request")
    last_seen_at: Optional[datetime] = Field(None, description="When Longhouse last observed the request")
    resolved_at: Optional[datetime] = Field(None, description="When the request resolved")
    expires_at: Optional[datetime] = Field(None, description="Optional provider/request expiry")


class SessionRuntimeDisplayResponse(BaseModel):
    truth_tier: TruthTier = Field(..., description="Runtime truth tier")
    signal_tier: SignalTier = Field(..., description="Strongest source signal tier")
    state: Optional[PresenceState] = Field(..., description="Canonical presence state, or null when unknown")
    tone: Tone = Field(..., description="Stable visual tone for clients")
    headline: str = Field(..., description="Primary user-facing runtime label")
    detail: Optional[str] = Field(..., description="Secondary user-facing runtime label, or null")
    phase_label: str = Field(..., description="Compact phase label for cards and strips")
    compact_tool_label: Optional[str] = Field(..., description="Normalized tool label for display, or null")
    is_live: bool = Field(..., description="True when the session is actively executing")
    is_executing: bool = Field(..., description="True when the agent is thinking or running a tool")
    needs_attention: bool = Field(..., description="True when the user should respond or approve")
    is_idle: bool = Field(..., description="True when the runtime is waiting for another turn")
    is_stalled: bool = Field(..., description="True when a provider explicitly reports stalled state")
    is_managed_local_truth: bool = Field(..., description="True when runtime truth is from a managed-local control path")
    has_signal: bool = Field(..., description="True when clients should render runtime state")
    control_path: ControlPath = Field(..., description="Does Longhouse own a control path?")
    activity_recency: ActivityRecency = Field(..., description="How recently we heard from this session")
    lifecycle: Lifecycle = Field(..., description="Session lifecycle. Closed only with ground truth.")
    host_state: HostState = Field(..., description="Host/machine verifiability")
    terminal_reason: Optional[TerminalReason] = Field(
        ...,
        description="Why the session is closed (when lifecycle=='closed'), else null",
    )
    pause_request: Optional[SessionPauseRequestProjectionResponse] = Field(
        None,
        description="Active structured provider question, when the runtime is waiting for an answer.",
    )


class SessionTranscriptPreviewResponse(UTCBaseModel):
    event_id: int = Field(..., description="AgentEvent id for this preview row")
    text: str = Field(..., description="Transcript preview text from the event ledger")
    role: str = Field("assistant", description="Transcript role for the provisional item")
    tool_name: Optional[str] = None
    tool_input_json: Any = None
    tool_output_text: Optional[str] = None
    tool_call_id: Optional[str] = None
    tool_call_state: Optional[Literal["running", "completed", "dropped"]] = None
    tool_intent: Optional[str] = Field(None, description="Same as the event field: the call's one-line text")
    tool_intent_source: Optional[Literal["authored", "derived"]] = Field(None, description="Same as the event field")
    tool_target: Optional[str] = Field(None, description="Same as the event field: the call's literal target")
    kind: Optional[Literal["reply", "thinking", "tool", "subagent"]] = Field(
        None,
        description=(
            "What the preview is. Absent: a reply when there is no tool_name, else a tool. thinking is sent only on the live stream, "
            "to a connection that asked for it with preview_kinds=thinking."
        ),
    )
    event_origin: str = Field(..., description="Event origin: durable|live_provisional")
    timestamp: Optional[datetime] = Field(None, description="Event timestamp used for transcript ordering")
    is_provisional: bool = Field(..., description="True when the preview is from an active provisional event")
    is_complete: bool = Field(
        False,
        description="True when the provider bridge reported this provisional turn complete",
    )
    content_cursor: Optional[str] = Field(None, description="Monotonic live snapshot cursor for provisional previews")
    is_stale: bool = Field(False, description="True when the provisional preview is too old to render as live output")
    stale_reason: Optional[Literal["freshness_window_expired", "missing_preview_timestamp", "superseded_by_durable"]] = Field(
        None,
        description="Why a provisional preview is stale, when known.",
    )


class TimelineBadgePresentationResponse(UTCBaseModel):
    label: str = Field(..., description="Stable user-facing badge label")
    tone: str = Field(..., description="Stable visual tone token for clients")


class TimelineStatusPresentationResponse(TimelineBadgePresentationResponse):
    seen_at: Optional[datetime] = Field(None, description="Signal timestamp for stale status copy")
    seen_at_prefix: str = Field(..., description="Server-owned word that qualifies the status timestamp")


class TimelineCardPresentationResponse(UTCBaseModel):
    ownership: TimelineBadgePresentationResponse = Field(..., description="Managed/unmanaged badge")
    status: TimelineStatusPresentationResponse = Field(..., description="Primary timeline status badge")
    border_tone: str = Field("inactive", description="Stable tone token for the card edge/outline")


class TurnEndPendingBackgroundResponse(BaseModel):
    """Background work still running at the point the turn ended."""

    details: list[str] | None = Field(None, description="Task outcomes recorded after this turn, or the last known task identity")
    count: int = Field(..., description="How many pieces of background work were still running")
    kinds: dict[str, int] = Field(default_factory=dict, description="The same work counted by delegation kind (shell, subagent, ...)")
    summary: str = Field(..., description="Server-owned counted nouns every client renders verbatim, e.g. '2 commands'")


class TurnEndResponse(BaseModel):
    """The provider's own accounting for the turn that ended on this event."""

    duration_ms: int = Field(..., description="Wall-clock milliseconds the provider reported for the turn")
    ended_at: datetime = Field(..., description="When the provider reported the turn done")
    message_count: Optional[int] = Field(None, description="Provider message count at turn end, when reported")
    outcome: Literal["completed", "aborted", "interrupted", "error"] = Field(
        "completed",
        description="Whether the provider finished the turn, aborted, the user interrupted it, or it failed (error)",
    )
    stop_hook_continued: Optional[bool] = Field(None, description="Whether a stop hook prevented stopping and continued")
    stop_hook_summary: Optional[str] = Field(None, description="Optional stop hook summary reported at turn end")
    source: Optional[str] = Field(None, description="Signal source that closed the turn (e.g. turn_duration, stop_hook_summary)")
    pending_background_agents: Optional[int] = Field(
        None,
        description="Count of background agents still running when this turn ended, when reported by the provider",
    )
    pending_background: Optional[TurnEndPendingBackgroundResponse] = Field(
        None,
        description="Background work the transcript shows still running when the turn ended, when the provider reports no count of its own",
    )


class SessionRecapResponse(BaseModel):
    """The provider's own catch-up note, written when the user was away."""

    text: str = Field(..., description="Recap text as the provider wrote it, terminal chrome removed")
    at: datetime = Field(..., description="When the provider wrote the recap")


class SessionGoalResponse(BaseModel):
    """The goal the provider is working toward (Codex, OMP or Antigravity `/goal`), as it last recorded it.

    Absent once the provider records the goal complete, cancelled or cleared.
    """

    objective: str = Field(..., description="The goal as the user set it")
    status: str = Field(..., description="The provider's goal status, e.g. active")
    at: datetime = Field(..., description="When the provider last recorded the goal")
    tokens_used: Optional[int] = Field(None, description="Tokens the provider has spent on the goal so far")
    token_budget: Optional[int] = Field(None, description="Token budget the user set for the goal, when one was set")
    time_used_seconds: Optional[int] = Field(None, description="Seconds the provider has spent on the goal so far")


class SessionSyncWarningResponse(BaseModel):
    """Host machine transcript-shipping fault surfaced when output may lag live activity."""

    status: str = Field(..., description="Machine sync status: broken|degraded")
    device_id: str = Field(..., description="Host machine device id")
    headline: str = Field(..., description="Short user-facing warning headline")
    detail: Optional[str] = Field(None, description="Concrete sync fault summary from machine heartbeat")


class SessionChecklistItemResponse(BaseModel):
    """One item in an agent-maintained work checklist."""

    id: Optional[str] = Field(None, description="Provider-local item id when supplied")
    title: str = Field(..., description="Short step title")
    status: str = Field(..., description="Canonical item status: pending|in_progress|completed|skipped|failed")
    active_title: Optional[str] = Field(None, description="Present-continuous label shown while this item is in progress")
    group: Optional[str] = Field(None, description="Optional phase or group heading")


class SessionChecklistCountsResponse(BaseModel):
    """Compact progress counts for a session checklist."""

    total: int = Field(..., ge=0)
    done: int = Field(..., ge=0)
    in_progress: int = Field(0, ge=0)


class SessionChecklistResponse(BaseModel):
    """Current agent-maintained task checklist projected from session.checklist provider facts."""

    items: list[SessionChecklistItemResponse] = Field(default_factory=list)
    counts: SessionChecklistCountsResponse
    current_title: Optional[str] = Field(None, description="Active or next pending item title for collapsed chrome")
    updated_at: datetime = Field(..., description="When the latest checklist update was recorded")
    provider_tool: Optional[str] = Field(None, description="Provider tool that authored the latest update")
    explanation: Optional[str] = Field(None, description="Optional short plan summary (e.g. Codex update_plan)")
    truncated: bool = Field(False, description="True when the source checklist exceeded the bounded fact cap")
    state: str = Field("active", description="Lifecycle state: active|complete|stale")


class SessionRateLimitResponse(BaseModel):
    """Latest quota bucket snapshot reported by the provider."""

    kind: str = Field(..., description="Rate-limit bucket name, e.g. five_hour or seven_day")
    percent_used: Optional[float] = Field(None, description="Percentage of quota used (0-100)")
    resets_at: Optional[str] = Field(None, description="ISO-8601 quota reset timestamp when reported")


class SessionCronResponse(BaseModel):
    """Scheduled prompt registered inside the provider session."""

    id: str = Field(..., description="Scheduler job id")
    schedule: str = Field(..., description="Cron expression or interval")
    recurring: bool = Field(False, description="Whether the schedule recurs")
    prompt: Optional[str] = Field(None, description="Scheduled prompt preview")


class SessionWorktreeResponse(BaseModel):
    """Active or last provider worktree context for the session."""

    name: Optional[str] = Field(None, description="Worktree name")
    branch: Optional[str] = Field(None, description="Worktree git branch")
    path: Optional[str] = Field(None, description="Worktree filesystem path")
    original_cwd: Optional[str] = Field(None, description="Original working directory before entering worktree")
    original_branch: Optional[str] = Field(None, description="Original git branch before entering worktree")


class UsageLatestResponse(BaseModel):
    """The provider's usage on the last model response (step): model, effort, context size."""

    model: Optional[str] = Field(None, description="Model id the provider reported")
    model_label: Optional[str] = Field(None, description="Clean formatted model display name (without route or effort)")
    upstream_provider: Optional[str] = Field(
        None,
        description="Upstream LLM/billing route when disambiguating (e.g. 'bedrock', 'cursor', 'openrouter')",
    )
    effort: Optional[str] = Field(None, description="Reasoning effort the provider reported")
    context_tokens: int = Field(..., description="The provider's own context size after the last model response")
    context_window: Optional[int] = Field(None, description="The model's context window, when the provider reports it")
    context_window_source: Optional[Literal["native", "derived"]] = Field(
        None,
        description="How context_window was resolved: 'native' when provider telemetry supplies it or 'derived' from a non-ambiguous lookup, else null",
    )
    compaction_threshold: Optional[int] = Field(
        None,
        description="Provider auto-compaction token threshold when natively reported, distinct from model context_window",
    )
    output_tokens: int = Field(..., description="Output tokens on that response")
    thinking_tokens: Optional[int] = Field(None, description="Thinking tokens on that response, when reported")
    used_percent: Optional[float] = Field(None, description="Context window used percentage (0-100), when reported")
    cost_usd: Optional[float] = Field(None, description="Cumulative session cost in USD, when reported")
    cumulative_duration_ms: Optional[int] = Field(None, description="Cumulative session duration in ms, when reported")
    rate_limits: Optional[list[SessionRateLimitResponse]] = Field(None, description="Latest provider rate-limit snapshots")
    at: datetime = Field(..., description="When that response was written")
    label: str = Field(
        ...,
        description="The model/context line every client renders verbatim, e.g. 'opus 5 · high · 501k ctx'",
    )


class LastTurnResponse(BaseModel):
    """The most recent turn the provider reported as finished."""

    duration_ms: int = Field(..., description="Wall-clock milliseconds of the last finished turn")
    ended_at: datetime = Field(..., description="When the last turn finished")
    event_id: Optional[str] = Field(None, description="The event the turn ended on, when it is known")
    outcome: Literal["completed", "aborted", "interrupted", "error"] = Field(
        "completed",
        description="Whether the provider finished the turn, aborted, the user interrupted it, or it failed (error)",
    )
    pending_background_agents: Optional[int] = Field(
        None,
        description="Count of background agents still running when this turn ended, when reported",
    )
    pending_background: Optional[TurnEndPendingBackgroundResponse] = Field(
        None,
        description="Background work the transcript shows still running when the last turn ended",
    )


class SessionInputReceiptResponse(BaseModel):
    """An accepted session input receipt and the durable event it became.

    ``origin`` distinguishes a user instruction from a provider wake.
    ``event_id`` is set once ingest links the receipt to its transcript entry.
    """

    client_request_id: Optional[str] = Field(None, description="Client idempotency key supplied with the send")
    intent: str = Field(..., description="auto|steer|follow_up")
    status: str = Field(..., description="queued|delivering|delivered|cancelled|failed")
    text: Optional[str] = Field(None, description="Accepted input text; absent from older Runtime Hosts")
    origin: str = Field("user", description="Turn origin: user|wake")
    created_at: Optional[datetime] = Field(None, description="When the send was accepted")
    event_id: Optional[str] = Field(None, description="Durable transcript event this send became, once linked")
    event_at: Optional[datetime] = Field(
        None,
        description="When that event happened (provider clock), once ingest has seen it; compare with the loaded page",
    )
    turn_state: Optional[str] = Field(
        None,
        description="State of the Console turn this send started, if any: queued|starting|active|draining|completed|failed|cancelled",
    )


class SessionResponse(UTCBaseModel):
    """Response for a single session."""

    id: str = Field(..., description="Session UUID")
    origin_kind: Optional[str] = Field(None, description="Canonical session origin: console or imported provider transcript.")
    provider: str = Field(..., description="AI provider")
    provider_session_id: Optional[str] = Field(
        None,
        description=(
            "Provider-native session id when bound (e.g. the Claude transcript UUID from "
            "`claude --resume`). Null for Shadow sessions whose Longhouse id is the native id."
        ),
    )
    project: Optional[str] = Field(None, description="Project name")
    device_id: Optional[str] = Field(None, description="Device ID")
    environment: Optional[str] = Field(None, description="Environment (production, development, test, e2e, automation)")
    cwd: Optional[str] = Field(None, description="Working directory")
    git_repo: Optional[str] = Field(None, description="Git remote URL")
    git_branch: Optional[str] = Field(None, description="Git branch")
    started_at: datetime = Field(..., description="Session start time")
    ended_at: Optional[datetime] = Field(None, description="Session end time")
    user_messages: int = Field(..., description="User message count")
    assistant_messages: int = Field(..., description="Assistant message count")
    tool_calls: int = Field(..., description="Tool call count")
    last_activity_at: Optional[datetime] = Field(None, description="Most recent transcript activity timestamp")
    timeline_anchor_at: Optional[datetime] = Field(None, description="Recency anchor used for timeline ordering")
    runtime_phase: Optional[str] = Field(None, description="Canonical runtime phase")
    phase_started_at: Optional[datetime] = Field(None, description="When the current runtime phase began")
    last_progress_at: Optional[datetime] = Field(None, description="Most recent progress signal timestamp")
    runtime_source: Optional[str] = Field(None, description="Materialized runtime source: semantic|progress|fallback")
    terminal_state: Optional[str] = Field(None, description="Terminal runtime state when known")
    runtime_version: Optional[int] = Field(None, description="Monotonic runtime version for patch ordering")
    status: Optional[str] = Field(None, description="Derived runtime status (working, active, idle, completed)")
    presence_state: Optional[str] = Field(None, description="Fresh presence signal when available")
    presence_tool: Optional[str] = Field(None, description="Tool currently executing (when applicable)")
    presence_updated_at: Optional[datetime] = Field(None, description="When presence was last signalled")
    last_live_at: Optional[datetime] = Field(None, description="Most recent live-signal timestamp")
    display_phase: Optional[str] = Field(None, description="User-facing runtime phase label")
    active_tool: Optional[str] = Field(None, description="Active tool label for runtime display")
    confidence: Optional[str] = Field(None, description="Runtime confidence: live|stale")
    summary: Optional[str] = Field(None, description="Session summary")
    summary_title: Optional[str] = Field(None, description="Short session title (drifts as transcript grows)")
    anchor_title: Optional[str] = Field(None, description="Frozen, write-once headline; stable across the session's life")
    timeline_title: Optional[str] = Field(
        None,
        description=(
            "Resolved headline a client should render: trusted frozen anchor_title, else "
            "sanitized first message, else an explicit empty-session/structured fallback. "
            "Always non-empty. Clients render this verbatim — no client-side fallback ladder."
        ),
    )
    title_state: Optional[str] = Field(
        None,
        description="AI-title lifecycle: awaiting_input|pending|degraded|ready.",
    )
    title_source: Optional[str] = Field(
        None,
        description="Title provenance: ai|prompt|project. Non-ai sources are fallback context.",
    )
    hidden_from_default_timeline: bool = Field(
        False,
        description="True when canonical launch provenance excludes the session from the default timeline.",
    )
    launch_actor: Optional[str] = Field(None, description="Canonical actor that launched the session")
    launch_surface: Optional[str] = Field(None, description="Canonical surface that launched the session")
    summary_status: Optional[str] = Field(
        None,
        description=(
            "Honest summarization state: ready (summary present), pending (task queued/running), "
            "failed (terminal — won't auto-retry), unavailable (no task / too little content). "
            "Tiebreaker: ready > pending > failed > unavailable."
        ),
    )
    first_user_message: Optional[str] = Field(None, description="First user message (truncated)")
    match_event_id: Optional[int | str] = Field(None, description="Matching event id for search queries")
    match_snippet: Optional[str] = Field(None, description="Snippet of matching content")
    match_role: Optional[str] = Field(None, description="Role for matching event")
    match_score: Optional[float] = Field(None, description="Semantic similarity score (0-1) when result is from vector search")
    thread_root_session_id: str = Field(..., description="Logical thread root session UUID")
    thread_head_session_id: str = Field(..., description="Current writable head session UUID")
    thread_continuation_count: int = Field(..., description="Number of concrete continuations in this logical thread")
    _continuation_lineage: Optional[dict[str, Any]] = PrivateAttr(default=None)
    continued_from_session_id: Optional[str] = Field(None, description="Parent continuation session UUID")
    continuation_kind: Optional[str] = Field(
        None,
        description="Kernel branch kind for non-root threads; null for root threads",
    )
    origin_label: Optional[str] = Field(None, description="User-facing execution origin label")
    provider_sign_in_notice: Optional[str] = Field(
        None,
        description=(
            "Warning to show above the composer when the session's machine reports its provider signed out. "
            "Advice from the machine's last readiness report; sending stays allowed."
        ),
    )
    home_label: Optional[str] = Field(None, description="User-facing home label, e.g. On this Mac|Hosted|Moved to cloud")
    branched_from_event_id: Optional[int] = Field(None, description="Event id where this continuation branched")
    is_writable_head: bool = Field(False, description="True when this session is the current writable head")
    is_sidechain: bool = Field(False, description="True when session is a Task sub-agent (not human-initiated)")
    control: Optional[SessionControlResponse] = Field(None, description="Host-control and managed-launch debugging detail")
    capabilities: SessionCapabilitiesResponse = Field(..., description="Canonical session capability flags")
    session_state: SessionStateFacts = Field(..., description="Versioned orthogonal session facts and presentation")
    runtime_display: SessionRuntimeDisplayResponse = Field(..., description="Server-derived display state for clients")
    transcript_preview: Optional[SessionTranscriptPreviewResponse] = Field(
        None,
        description="Latest renderable transcript preview sourced from the event ledger.",
    )
    input_receipts: list[SessionInputReceiptResponse] = Field(
        default_factory=list,
        description="Recent sends Longhouse accepted for this session, with the durable event each became once linked.",
    )
    last_turn: Optional[LastTurnResponse] = Field(
        None,
        description="The most recent turn the provider reported as finished, from its own transcript accounting.",
    )
    recap: Optional[SessionRecapResponse] = Field(
        None,
        description="The provider's latest away recap for this session, when it wrote one.",
    )
    goal: Optional[SessionGoalResponse] = Field(
        None,
        description="The goal the provider is working toward in goal mode, absent when no goal is running.",
    )
    sync_warning: Optional[SessionSyncWarningResponse] = Field(
        None,
        description="Present when this session's host machine has broken or stalled transcript shipping, so output may lag behind live activity.",
    )
    checklist: Optional[SessionChecklistResponse] = Field(
        None,
        description="Current agent-maintained task checklist (steps/todos/plan) projected from transcript facts.",
    )
    selected_model: Optional[str] = Field(
        None,
        description=(
            "Model selected for future Console turns from the session's provider configuration. "
            "Distinct from usage_latest.model, which is the model the provider observed on the last completed turn."
        ),
    )
    selected_effort: Optional[str] = Field(
        None,
        description=(
            "Reasoning effort Longhouse launches this Console session's provider with. "
            "Distinct from usage_latest.effort, which the provider recorded on its last reply."
        ),
    )
    usage_latest: Optional[UsageLatestResponse] = Field(
        None,
        description="Model, effort and context size from the provider's last model response.",
    )
    permission_mode: Optional[str] = Field(
        None,
        description="Current provider permission mode reported by hooks or transcript.",
    )
    provider_title: Optional[str] = Field(
        None,
        description="Latest provider-emitted auto title.",
    )
    worktree: Optional[SessionWorktreeResponse] = Field(
        None,
        description="Active or last provider worktree metadata.",
    )
    session_crons: list[SessionCronResponse] = Field(
        default_factory=list,
        description="Scheduled crons currently active in this provider session.",
    )
    pending_background_agent_count: int = Field(
        0,
        description="Number of pending or waiting background agents reported for this session.",
    )
    timeline_card: TimelineCardPresentationResponse = Field(
        ...,
        description="Server-derived timeline-card presentation",
    )
    user_hidden_from_timeline: bool = Field(False, description="User has hidden this session from default timeline and search views")
    #: Launch lifecycle lives on `session_state.launch`, which is what web and
    #: iOS read. The top-level aliases spelled the same readiness row a second
    #: way (`launching`/`launch_failed` against the fact's
    #: `pending`/`failed`), and a second spelling is what let one surface bind
    #: to the copy the interaction reducer did not read. `execution_lifetime`
    #: stays: it has no equivalent on the fact.
    execution_lifetime: Optional[ExecutionLifetime] = Field(
        None,
        description="Remote launch execution lifetime: one_shot|live_control; null when there is no launch attempt",
    )


class SessionSummaryResponse(UTCBaseModel):
    """Response for session summaries (picker UI)."""

    id: str = Field(..., description="Session UUID")
    project: Optional[str] = Field(None, description="Project name")
    provider: str = Field(..., description="AI provider")
    cwd: Optional[str] = Field(None, description="Working directory")
    git_branch: Optional[str] = Field(None, description="Git branch")
    started_at: datetime = Field(..., description="Session start time")
    ended_at: Optional[datetime] = Field(None, description="Session end time")
    duration_minutes: Optional[int] = Field(None, description="Duration in minutes")
    turn_count: int = Field(..., description="Number of user messages (exchanges)")
    last_user_message: Optional[str] = Field(None, description="Last user message (truncated)")
    last_ai_message: Optional[str] = Field(None, description="Last assistant message (truncated)")


class SessionsSummaryResponse(BaseModel):
    """Response for session summary list."""

    sessions: List[SessionSummaryResponse]
    total: int


class MachineSessionResponse(UTCBaseModel):
    """A session as an agent reading the archive needs it.

    ``SessionResponse`` is the browser's shape. Roughly four fifths of its bytes
    are control and presentation state — composer placeholder copy, control
    leases, per-action availability reasons, timeline card tones — which describe
    what a UI may offer for a session that is usually already over. Ten of those
    on a search response exceeded the MCP token cap before a single transcript
    line came back, so the machine surface projects only what answers a question
    an agent actually asks: which session is this, is it mine, when was it, how
    big is it, and why did it match.
    """

    id: str = Field(..., description="Session UUID")
    provider: str = Field(..., description="AI provider")
    provider_session_id: Optional[str] = Field(
        None,
        description="Provider-native session id when bound; null when the Longhouse id is the native id.",
    )
    origin_kind: Optional[str] = Field(None, description="Canonical session origin")
    project: Optional[str] = Field(None, description="Project name")
    device_id: Optional[str] = Field(None, description="Device ID")
    environment: Optional[str] = Field(None, description="Environment")
    cwd: Optional[str] = Field(None, description="Working directory")
    git_repo: Optional[str] = Field(None, description="Git remote URL")
    git_branch: Optional[str] = Field(None, description="Git branch")
    started_at: datetime = Field(..., description="Session start time")
    ended_at: Optional[datetime] = Field(None, description="Session end time")
    last_activity_at: Optional[datetime] = Field(None, description="Most recent transcript activity")
    user_messages: int = Field(..., description="User message count")
    assistant_messages: int = Field(..., description="Assistant message count")
    tool_calls: int = Field(..., description="Tool call count")
    title: Optional[str] = Field(None, description="Resolved headline for this session")
    anchor_title: Optional[str] = Field(None, description="Frozen AI-generated headline when one exists")
    title_state: Optional[str] = Field(None, description="AI-title lifecycle: awaiting_input|pending|degraded|ready")
    title_source: Optional[str] = Field(None, description="Title provenance: user|ai|provider|prompt|project")
    hidden_from_default_timeline: bool = Field(
        False,
        description="True when canonical launch provenance excludes the session from the default timeline.",
    )
    launch_actor: Optional[str] = Field(None, description="Canonical actor that launched the session")
    launch_surface: Optional[str] = Field(None, description="Canonical surface that launched the session")
    summary: Optional[str] = Field(None, description="Session summary when one exists")
    first_user_message: Optional[str] = Field(None, description="First user message (truncated)")
    is_sidechain: bool = Field(False, description="True when session is a sub-agent, not human-initiated")
    searchable: bool = Field(False, description="True when the archived transcript is indexed for search")
    thread_root_session_id: Optional[str] = Field(None, description="Logical thread root session UUID")
    thread_head_session_id: Optional[str] = Field(None, description="Current writable head session UUID")
    continued_from_session_id: Optional[str] = Field(None, description="Parent continuation session UUID")
    match_event_id: Optional[int | str] = Field(None, description="Matching event id when this came from a search")
    match_snippet: Optional[str] = Field(None, description="Snippet of matching content")
    match_role: Optional[str] = Field(None, description="Role of the matching event")
    match_score: Optional[float] = Field(None, description="Match score when the result came from vector search")


def project_machine_session(session: SessionResponse) -> MachineSessionResponse:
    """Narrow a browser session payload to the machine surface's fields."""

    return MachineSessionResponse(
        id=session.id,
        provider=session.provider,
        provider_session_id=session.provider_session_id,
        origin_kind=session.origin_kind,
        project=session.project,
        device_id=session.device_id,
        environment=session.environment,
        cwd=session.cwd,
        git_repo=session.git_repo,
        git_branch=session.git_branch,
        started_at=session.started_at,
        ended_at=session.ended_at,
        last_activity_at=session.last_activity_at,
        user_messages=session.user_messages,
        assistant_messages=session.assistant_messages,
        tool_calls=session.tool_calls,
        title=session.timeline_title or session.anchor_title or session.summary_title,
        anchor_title=session.anchor_title,
        title_state=session.title_state,
        title_source=session.title_source,
        hidden_from_default_timeline=session.hidden_from_default_timeline,
        launch_actor=session.launch_actor,
        launch_surface=session.launch_surface,
        summary=session.summary,
        first_user_message=session.first_user_message,
        is_sidechain=session.is_sidechain,
        # The one state fact that changes what an agent can do next: whether the
        # transcript can be searched or only read.
        searchable=bool(getattr(session.session_state.transcript, "searchable", False)),
        thread_root_session_id=session.thread_root_session_id,
        thread_head_session_id=session.thread_head_session_id,
        continued_from_session_id=session.continued_from_session_id,
        match_event_id=session.match_event_id,
        match_snippet=session.match_snippet,
        match_role=session.match_role,
        match_score=session.match_score,
    )


class MachineSearchLaneFailure(BaseModel):
    """A search-session lane that could not contribute a complete result."""

    model_config = ConfigDict(extra="forbid", strict=True)

    lane: Literal["lexical", "dense", "catalog"]
    status_code: int = Field(ge=400, le=599)
    code: str = Field(min_length=1)
    message: str = Field(min_length=1)
    reason: Optional[str] = None


class MachineSearchCoverage(BaseModel):
    """What the lexical index holds and whether its projector is caught up."""

    model_config = ConfigDict(extra="forbid", strict=True)

    indexed_sessions: int = Field(ge=0)
    expected_sessions: int = Field(ge=0)
    complete: bool
    lagging_sessions: int = Field(ge=0)
    providers: List[str] = Field(default_factory=list)
    oldest_session_at: Optional[str] = None
    newest_session_at: Optional[str] = None
    # Indexing waits because stored bytes are near the disk ceiling; it resumes
    # once space is freed. Sessions keep syncing and open normally meanwhile.
    paused: bool = False

    @model_validator(mode="after")
    def validate_coverage_shape(self) -> "MachineSearchCoverage":
        if self.expected_sessions != self.indexed_sessions + self.lagging_sessions:
            raise ValueError("search coverage counts must include projector lag")
        if self.complete != (self.lagging_sessions == 0):
            raise ValueError("search coverage completeness must match projector lag")
        return self


class MachineSessionsListResponse(BaseModel):
    """Session list for the machine surface."""

    sessions: List[MachineSessionResponse]
    total: int
    has_real_sessions: bool = Field(
        True,
        description="True if any non-demo sessions exist.",
    )
    lanes: List[Literal["lexical", "dense", "catalog"]] = Field(default_factory=list)
    degraded: List[MachineSearchLaneFailure] = Field(default_factory=list)
    coverage: Optional[MachineSearchCoverage] = Field(
        None,
        description=(
            "Scope and freshness of the lexical index that was searched. A false "
            "`complete` means the projector has not finished, so hits and misses are "
            "not exhaustive."
        ),
    )


class SessionsListResponse(BaseModel):
    """Response for session list."""

    sessions: List[SessionResponse]
    total: int
    has_real_sessions: bool = Field(
        True,
        description=("True if any non-demo sessions exist (device_id != 'demo-mac'). False means only demo-seeded data is present."),
    )


class SessionThreadResponse(BaseModel):
    """Response for a logical thread and its concrete continuations."""

    root_session_id: str
    head_session_id: str
    sessions: List[SessionResponse]


class StartupContextItemResponse(UTCBaseModel):
    """One recent session summary for startup continuity injection."""

    session_id: str = Field(..., description="Session UUID")
    thread_root_session_id: str = Field(..., description="Logical thread root UUID")
    provider: str = Field(..., description="Session provider")
    started_at: datetime = Field(..., description="Session start time")
    age: str = Field(..., description="Human-readable recency label")
    summary_title: str = Field(..., description="Short session title")
    summary: str = Field(..., description="Sanitized summary text")


class StartupContextResponse(BaseModel):
    """Response envelope for startup continuity context."""

    project: str = Field(..., description="Project label used for lookup")
    session_count: int = Field(..., description="Number of sessions included in the context")
    items: List[StartupContextItemResponse] = Field(..., description="Recent project sessions used for continuity")
    startup_context: Optional[str] = Field(None, description="Rendered context block for provider hook injection")


class SessionPreviewMessage(UTCBaseModel):
    """Preview message entry for session picker."""

    role: str = Field(..., description="Message role")
    content: str = Field(..., description="Message content")
    timestamp: datetime = Field(..., description="Message timestamp")


class SessionPreviewResponse(BaseModel):
    """Response for session preview endpoint."""

    id: str = Field(..., description="Session UUID")
    messages: List[SessionPreviewMessage] = Field(..., description="Recent messages")
    total_messages: int = Field(..., description="Total message count")


class ActiveSessionResponse(UTCBaseModel):
    """Response for active session summary (Live Sessions UI)."""

    id: str = Field(..., description="Session UUID")
    project: Optional[str] = Field(None, description="Project name")
    provider: str = Field(..., description="AI provider")
    cwd: Optional[str] = Field(None, description="Working directory")
    git_branch: Optional[str] = Field(None, description="Git branch")
    started_at: datetime = Field(..., description="Session start time")
    ended_at: Optional[datetime] = Field(None, description="Session end time")
    last_activity_at: datetime = Field(..., description="Most recent transcript activity timestamp")
    timeline_anchor_at: datetime = Field(..., description="Recency anchor used for live ordering")
    runtime_phase: Optional[str] = Field(None, description="Canonical runtime phase")
    phase_started_at: Optional[datetime] = Field(None, description="When the current runtime phase began")
    last_progress_at: Optional[datetime] = Field(None, description="Most recent progress signal timestamp")
    runtime_source: Optional[str] = Field(None, description="Materialized runtime source: semantic|progress|fallback")
    terminal_state: Optional[str] = Field(None, description="Terminal runtime state when known")
    runtime_version: Optional[int] = Field(None, description="Monotonic runtime version for patch ordering")
    status: str = Field(..., description="Session status (working, active, idle, completed)")
    attention: str = Field(..., description="Attention level (auto by default)")
    duration_minutes: int = Field(..., description="Duration in minutes")
    last_user_message: Optional[str] = Field(None, description="Last user message (truncated)")
    last_assistant_message: Optional[str] = Field(None, description="Last assistant message (truncated)")
    message_count: int = Field(..., description="Total user + assistant messages")
    tool_calls: int = Field(..., description="Tool call count")
    presence_state: Optional[str] = Field(None, description="Real-time state: thinking|running|idle|needs_user|blocked")
    presence_tool: Optional[str] = Field(None, description="Tool currently executing (when state=running or blocked)")
    presence_updated_at: Optional[datetime] = Field(None, description="When presence was last signalled")
    last_live_at: Optional[datetime] = Field(None, description="Most recent live-signal timestamp")
    display_phase: Optional[str] = Field(None, description="User-facing runtime phase label")
    active_tool: Optional[str] = Field(None, description="Active tool label for runtime display")
    confidence: Optional[str] = Field(None, description="Runtime confidence: live|stale")
    home_label: Optional[str] = Field(None, description="User-facing home label, e.g. On this Mac|Hosted|Moved to cloud")
    control: Optional[SessionControlResponse] = Field(None, description="Host-control and managed-launch debugging detail")
    capabilities: SessionCapabilitiesResponse = Field(..., description="Canonical session capability flags")
    session_state: SessionStateFacts = Field(..., description="Versioned orthogonal session facts and presentation")
    runtime_display: SessionRuntimeDisplayResponse = Field(..., description="Server-derived display state for clients")


class ActiveSessionsResponse(UTCBaseModel):
    """Response for active session list."""

    sessions: List[ActiveSessionResponse]
    total: int
    last_refresh: datetime


class WallSessionResponse(UTCBaseModel):
    """A session's raw signal for the wall view. Schema-on-read: raw timestamps,
    no status bucketing. The consuming agent or UI decides relevance."""

    session_id: str
    device_name: Optional[str] = None
    device_id: Optional[str] = None
    cwd: Optional[str] = None
    git_repo: Optional[str] = None
    git_branch: Optional[str] = None
    project: Optional[str] = None
    provider: str
    summary_title: Optional[str] = None
    started_at: Optional[datetime] = None
    last_event_at: Optional[datetime] = None
    last_user_message_at: Optional[datetime] = None
    last_tool_call_at: Optional[datetime] = None
    has_live_presence: bool = False
    presence_state: Optional[str] = None
    kernel_control_label: Optional[Literal["live", "reattach", "search-only", "imported"]] = Field(
        None,
        description="Raw kernel-projected control bucket. Not runtime/offline clamped.",
    )
    kernel_live_control_available: bool = Field(False, description="Raw kernel live-control bit before runtime/offline clamping.")
    kernel_host_reattach_available: bool = Field(False, description="Raw kernel host-reattach bit before lifecycle clamping.")
    kernel_observe_only: bool = Field(False, description="Raw kernel bit: Longhouse can observe output but not steer.")
    kernel_search_only: bool = Field(False, description="Raw kernel bit: imported/search-only transcript.")
    kernel_staleness_reason: Optional[str] = Field(None, description="Raw kernel reason live control is unavailable, when known.")
    user_messages: int = 0
    assistant_messages: int = 0
    tool_calls: int = 0


class WallResponse(UTCBaseModel):
    """Wall query response — sessions indexed by raw signal."""

    sessions: List[WallSessionResponse]
    total: int


class InputAttachmentResponse(BaseModel):
    """One image attached to a Longhouse send."""

    filename: str
    mime_type: str
    byte_size: int
    url: Optional[str] = Field(
        None,
        description="Owner-authenticated URL of the image; it expires 24 h after the send (then 404)",
    )


class InputOriginResponse(BaseModel):
    """Semantic origin for a transcript input linked to a Longhouse receipt."""

    authored_via: Literal["longhouse", "terminal"] = Field(
        ...,
        description="Where this user input was authored: longhouse|terminal",
    )
    origin: str = Field("user", description="Turn origin: user|wake")
    session_input_id: Optional[int] = Field(None, description="SessionInput row when authored through Longhouse")
    client_request_id: Optional[str] = Field(
        None,
        description="Client idempotency key when supplied by the Longhouse client",
    )
    attachments: List[InputAttachmentResponse] = Field(
        default_factory=list,
        description="Images attached to this send whose bytes are still kept, in upload order",
    )
    attachment_count: int = Field(
        0,
        description="How many images the send carried; can exceed len(attachments) once the bytes expired",
    )
    attachment_urls: List[str] = Field(
        default_factory=list,
        description="Deprecated: the URLs of `attachments`, for iOS builds that predate it",
    )


class ToolCallState(str, Enum):
    """Per-event projection of tool-call lifecycle for assistant tool events.

    Computed server-side from event pairings + session lifecycle. Clients must
    not re-derive this; the server is authoritative.

    - ``running``: assistant tool call is awaiting its result and the session
      is still active and recent.
    - ``completed``: a paired tool result has been observed.
    - ``dropped``: the result will never arrive (session is closed, or the
      call is older than the dropped-tool age threshold), or the background
      task it started was cancelled.
    - ``failed``: the provider marked the call's result as an error.
    """

    RUNNING = "running"
    COMPLETED = "completed"
    DROPPED = "dropped"
    FAILED = "failed"


class EventMediaRefResponse(UTCBaseModel):
    """Projected media reference for an event."""

    sha256: str = Field(..., description="Content-addressed media sha256")
    media_state: str = Field(..., description="Media lifecycle state: pending|present|failed")
    mime_type: Optional[str] = Field(None, description="Stored media MIME type when present")
    byte_size: Optional[int] = Field(None, description="Stored media byte size when present")
    blob_url: str = Field(..., description="Browser/API blob URL")
    thumb_url: Optional[str] = Field(None, description="Browser/API thumbnail URL when a thumbnail exists")
    width: Optional[int] = Field(None, description="Intrinsic pixel width, so a row can reserve layout")
    height: Optional[int] = Field(None, description="Intrinsic pixel height, so a row can reserve layout")
    source_path: Optional[str] = Field(None, description="Provider source path that contained the media reference")
    source_offset: Optional[int] = Field(None, description="Provider source byte offset for the media reference")
    json_pointer: Optional[str] = Field(None, description="JSON pointer to the redacted media field when known")
    original_kind: str = Field(..., description="Original media source kind")


class ToolPresentationChildResponse(UTCBaseModel):
    """One structurally recovered operation inside a provider wrapper."""

    version: int
    child_id: str
    disposition: Literal["exact", "parsed", "generic", "unknown", "invalid"]
    tool_name: str
    label: str
    icon: str
    color: str
    tier: Literal["noise", "context", "action"]
    aggregate: Optional[Literal["search", "read", "list", "wait"]] = None
    mcp_namespace: Optional[str] = None
    tool_input_json: Any = None
    rule_id: str
    source_span: List[int] = Field(default_factory=list)
    input_complete: bool = False
    result_forwarded: bool = False


class ShellSummaryOperationResponse(UTCBaseModel):
    """One privacy-bounded executable shape parsed from literal shell source."""

    key: str
    label: str
    executable: str
    subcommands: List[str] = Field(default_factory=list)
    count: int = 1


class ShellCommandSummaryResponse(UTCBaseModel):
    """Disposable syntactic shell summary; never evidence of process execution."""

    version: int
    confidence: Literal["syntactic", "partial", "opaque"]
    operations: List[ShellSummaryOperationResponse] = Field(default_factory=list)
    candidate_count: int = 0
    truncated: bool = False
    dynamic: bool = False
    parse_error: Optional[str] = None
    parser_id: str
    shape_registry_version: int


class ToolPresentationResponse(UTCBaseModel):
    """Disposable read-time lens over an immutable provider tool event."""

    version: int
    disposition: Literal["exact", "parsed", "generic", "unknown", "invalid"]
    tool_name: str
    source_tool_name: str
    execution_method: Optional[str] = None
    label: str
    icon: str
    color: str
    tier: Literal["noise", "context", "action"]
    aggregate: Optional[Literal["search", "read", "list", "wait"]] = None
    mcp_namespace: Optional[str] = None
    tool_input_json: Any = None
    rule_id: str
    wrapper_recedes: bool = False
    children: List[ToolPresentationChildResponse] = Field(default_factory=list)
    shell_summary: Optional[ShellCommandSummaryResponse] = None


class CompactionResponse(UTCBaseModel):
    """One context compaction record, as the provider wrote it.

    Rows that share ``key`` are parts of one compaction; a marker's ``covers``
    lists the other keys its summary may carry. Every count is one the
    provider recorded, except those named in ``derived``. Spec:
    control-plane/docs/specs/context-compaction.md.
    """

    key: str = Field(..., description="The provider's own id for the compaction")
    part: Literal["marker", "summary", "whole"] = Field(
        ..., description="marker (the boundary), summary (the text the agent resumed from), or whole (both in one record)"
    )
    kind: Literal["full", "micro"] = Field(
        "full", description="full (the conversation replaced by a summary) or micro (old tool output cleared, conversation kept)"
    )
    trigger: Optional[str] = Field(None, description="auto or manual, as the provider named it")
    pre_tokens: Optional[int] = Field(None, description="Context tokens before the compaction")
    post_tokens: Optional[int] = Field(None, description="Context tokens after the compaction")
    summary_tokens: Optional[int] = Field(None, description="Tokens the provider spent writing the summary")
    tokens_saved: Optional[int] = Field(None, description="Tokens a microcompact cleared")
    duration_ms: Optional[int] = Field(None, description="How long the compaction took")
    summary: Optional[Literal["text", "encrypted"]] = Field(
        None, description="text when this row's content_text is the summary; encrypted when the provider stored it unreadable"
    )
    derived: List[str] = Field(default_factory=list, description="Counts computed from several provider fields rather than recorded")
    covers: List[str] = Field(default_factory=list, description="Other keys that name this same compaction")
    legacy: bool = Field(False, description="Read from a render made before the engine recorded compactions; key is the row's own")


class ItemCommandResponse(BaseModel):
    """A slash command on a user row, as the provider's transcript recorded it."""

    name: str = Field(..., description="The command's name without the slash, e.g. goal")
    description: Optional[str] = Field(None, description="What the command does, in the provider's own words")
    recognized: bool = Field(
        True,
        description=(
            "False when the provider's transcript proves a leading /name reached the model as plain text "
            "instead of running as a command (e.g. a typo like /gaol in Antigravity)."
        ),
    )


class ItemFactsResponse(UTCBaseModel):
    """Canonical item facts the host normalizer asserted for one row."""

    kind: Optional[Literal["reasoning", "turn_end", "tool_start", "compaction"]] = Field(
        None,
        description=(
            "reasoning, turn_end, tool_start (a provisional tool call its complete call row replaces), "
            "or compaction (the event's compaction object describes it); absent for ordinary rows"
        ),
    )
    phase: Optional[Literal["commentary", "final"]] = Field(None, description="Assistant text: narration inside a turn, or its answer")
    phase_source: Optional[Literal["native", "derived"]] = Field(
        None, description="native when the provider labels the phase, derived from its stop reason or call structure"
    )
    visibility: Optional[Literal["full", "summary", "withheld"]] = Field(None, description="How much reasoning the provider exposed")
    intent: Optional[str] = Field(None, description="The agent's stated purpose for a tool call")
    end_reason: Optional[Literal["completed", "interrupted", "aborted", "error", "length", "hook_continued", "unknown"]] = Field(
        None, description="Why the turn ended"
    )
    outcome: Optional[Literal["failed", "background"]] = Field(
        None,
        description=(
            "How a tool call ended: failed (the provider marked its result an error) "
            "or background (it returned a handle to work that keeps running)"
        ),
    )
    provider_time: Optional[datetime] = Field(
        None,
        description=(
            "The time the provider stamped on the row, when it is earlier than the event's timestamp, "
            "which is when the row sorts. A message the user sends mid-turn to Antigravity sorts after "
            "the steps that were still running and shows this time."
        ),
    )
    command: Optional[ItemCommandResponse] = Field(
        None,
        description=(
            "On a user row: the slash command the provider says it ran for this text, by its own record "
            "(Antigravity lists a command it recognized beside the message). Absent when the provider recorded none."
        ),
    )
    goal_end: Optional[Literal["complete", "cancelled"]] = Field(
        None, description="On an assistant row: this reply ended the goal the provider was working toward"
    )


class EventResponse(UTCBaseModel):
    """Response for a single event."""

    id: int | str = Field(..., description="Stable legacy or storage-v2 event ID")
    cursor: Optional[str] = Field(
        None,
        description="Opaque storage-v2 transcript cursor; names this event for /event-bodies and delta reads",
    )
    role: str = Field(..., description="Message role")
    content_text: Optional[str] = Field(None, description="Message content")
    interaction_kind: Optional[str] = Field(
        None,
        description="Parser-owned semantic kind, e.g. provider_notification",
    )
    item: Optional[ItemFactsResponse] = Field(
        None,
        description="Canonical item facts: phase, reasoning visibility, tool intent, turn end",
    )
    raw_content_text: Optional[str] = Field(
        None,
        description="Raw provider content when it differs from display content",
    )
    input_origin: Optional[InputOriginResponse] = Field(
        None,
        description="Semantic origin for user-authored input events",
    )
    turn_end: Optional[TurnEndResponse] = Field(
        None,
        description="Set on the event a provider-reported turn ended on: 'Worked for 2m 9s · done 9:15 AM'",
    )
    tool_name: Optional[str] = Field(None, description="Tool name")
    tool_input_json: Any = Field(None, description="Lossless JSON tool input; may be an object, string, or scalar")
    tool_output_text: Optional[str] = Field(None, description="Tool output")
    tool_output_truncated: bool = Field(False, description="True when tool_output_text was shortened for this response")
    tool_output_original_chars: Optional[int] = Field(None, description="Original tool output length when truncated")
    tool_input_truncated: bool = Field(
        False,
        description="Lite pages: tool_input_json was cut to what its collapsed row needs; fetch the whole from /event-bodies",
    )
    tool_output_failed: bool = Field(
        False,
        description="Lite pages: the full output (not sent) reads as a structured failure",
    )
    tool_call_id: Optional[str] = Field(None, description="Cross-provider call/result linkage ID")
    tool_presentation: Optional[ToolPresentationResponse] = Field(
        None,
        description="Versioned read-time tool presentation with raw-provider provenance",
    )
    tool_intent: Optional[str] = Field(
        None,
        description=(
            "One-line label for this tool call: the provider-authored purpose when the agent wrote one, "
            "else text Longhouse derived from the arguments (path tail, pattern, query, first command line). "
            "tool_intent_source says which."
        ),
    )
    tool_intent_source: Optional[Literal["authored", "derived"]] = Field(
        None,
        description=(
            "authored: the agent wrote tool_intent as the call's purpose (OMP i, Claude/Cursor/OpenCode shell "
            "description, Antigravity toolSummary). derived: Longhouse built it from the arguments. "
            "Null when tool_intent is null."
        ),
    )
    tool_target: Optional[str] = Field(
        None,
        description=(
            "The literal target of this call: the full command, file path(s), pattern or URL. "
            "Clients show it on hover or as a mono line under an authored purpose; never a summary."
        ),
    )
    message_phase: Optional[Literal["commentary", "final_answer"]] = Field(
        None,
        description="Assistant text phase relative to tool execution vs turn completion",
    )
    reasoning_withheld: bool = Field(
        False,
        description="True when the provider returned a signature/redacted thinking block with no visible text",
    )
    task_notification: Optional[dict[str, Any]] = Field(
        None,
        description="Structured metadata for a Claude background task-notification row",
    )
    waiting_background_agents: Optional[int] = Field(
        None,
        description="Count of pending background agents when a turn ended waiting on them",
    )
    api_error: Optional[dict[str, Any]] = Field(
        None,
        description="Provider API error and retry notice metadata when applicable",
    )
    compaction: Optional[CompactionResponse] = Field(
        None,
        description="On a compaction_boundary row, the compaction this row records (or is part of)",
    )
    machine_sleep: Optional[dict[str, Any]] = Field(
        None,
        description="When this row says the session's machine was asleep: machine, slept_at, woke_at",
    )
    timestamp: datetime = Field(..., description="Event timestamp")
    in_active_context: bool = Field(
        True,
        description="True when event is inside the current active model context boundary",
    )
    branch_id: Optional[int] = Field(None, description="Session branch ID for rewind-aware projections")
    is_head_branch: bool = Field(True, description="True when event belongs to the active head branch")
    event_origin: str = Field("durable", description="Event origin: durable|live_provisional")
    provisional_state: Optional[str] = Field(None, description="Provisional lifecycle state when event_origin=live_provisional")
    provisional_cursor: Optional[str] = Field(None, description="Monotonic live snapshot cursor for provisional events")
    provisional_complete: bool = Field(False, description="True when the provider bridge reported the provisional turn complete")
    reconciled_event_id: Optional[int] = Field(None, description="Durable event id that replaced this provisional event")
    tool_call_state: Optional[ToolCallState] = Field(
        None,
        description=(
            "Lifecycle of an assistant tool call: running|completed|dropped|failed. "
            "Set only on assistant events that have tool_name. Server-authoritative."
        ),
    )
    media_refs: List[EventMediaRefResponse] = Field(
        default_factory=list,
        description="Content-addressed media objects referenced by this event",
    )


class TranscriptActionResponse(UTCBaseModel):
    """Provider-neutral lifecycle/control action projected into a transcript."""

    id: str = Field(..., description="Stable action id within the projection")
    kind: str = Field(..., description="Action kind, e.g. turn_interrupted")
    provider: Optional[str] = Field(None, description="Provider that emitted the action evidence")
    source: str = Field("unknown", description="Action source: user|remote_control|provider|system|unknown")
    provider_reason: Optional[str] = Field(None, description="Provider-specific reason or compatibility marker")
    event_id: Optional[int] = Field(None, description="Backing event id when the action projects from an event row")


class EventsListResponse(BaseModel):
    """Response for events list."""

    events: List[EventResponse]
    total: int
    branch_mode: str = Field("head", description="Branch projection mode: head|all")
    abandoned_events: int = Field(0, description="Events excluded from head projection due to rewind branches")
    generation_id: Optional[str] = Field(None, description="Storage-v2 render generation for cursor validation")
    next_cursor: Optional[str] = Field(None, description="Exclusive cursor for the next storage-v2 page")
    has_more: bool = Field(False, description="Whether another storage-v2 page is available")


class SessionProjectionItemResponse(UTCBaseModel):
    """One stitched item in a selected session's projected lineage path."""

    kind: str = Field(..., description="Projection item kind: event|seam|action")
    session_id: str = Field(..., description="Concrete session UUID for this item")
    timestamp: datetime = Field(..., description="Timestamp used for item ordering and display")
    event: Optional[EventResponse] = Field(None, description="Present when kind=event")
    action: Optional[TranscriptActionResponse] = Field(None, description="Present when kind=action")
    continued_from_session_id: Optional[str] = Field(None, description="Parent continuation session UUID for seams")
    continuation_kind: Optional[str] = Field(None, description="Kernel branch kind for seam items")
    origin_label: Optional[str] = Field(None, description="Origin label for seam items")
    parent_origin_label: Optional[str] = Field(None, description="Origin label for the parent segment")
    parent_continuation_kind: Optional[str] = Field(None, description="Kernel branch kind for the parent segment")
    branched_from_event_id: Optional[int] = Field(None, description="Event id where the child continuation branched")


class SessionProjectionResponse(BaseModel):
    """Response for a stitched lineage-path projection."""

    root_session_id: str
    focus_session_id: str
    head_session_id: str
    path_session_ids: List[str]
    items: List[SessionProjectionItemResponse]
    total: int
    page_offset: int = Field(0, description="Offset of the first item in this page within the full projection")
    branch_mode: str = Field("head", description="Branch projection mode: head|all")
    abandoned_events: int = Field(0, description="Events excluded from head projection due to rewind branches")
    generation_id: Optional[str] = Field(None, description="Storage-v2 render generation for cursor validation")
    next_cursor: Optional[str] = Field(None, description="Exclusive cursor for the next storage-v2 page")
    has_more: bool = Field(False, description="Whether another storage-v2 page is available")


class SessionWorkspaceRevisionResponse(BaseModel):
    """Durable fingerprint for session viewport-visible state."""

    latest_event_id: int | str | None = Field(
        0,
        description="Latest durable event id in the viewport signature: legacy integer or storage-v2 string",
    )
    latest_session_updated_at: Optional[datetime] = Field(None, description="Latest session row update in the viewport path")
    latest_runtime_signal_at: Optional[datetime] = Field(None, description="Latest runtime-state update in the viewport path")
    runtime_version_sum: int = Field(0, description="Sum of runtime versions in the viewport path")
    pause_request_count: int = Field(0, description="Active pause requests included in the viewport signature")
    pause_request_fingerprint: Optional[str] = Field(None, description="Hash of active pause-request viewport state")
    managed_control_count: int = Field(0, description="Managed control connections included in the viewport signature")
    managed_control_fingerprint: Optional[str] = Field(None, description="Hash of managed-control viewport state")
    live_preview_updated_at: Optional[datetime] = Field(None, description="Latest live preview update in the viewport path")
    thread_session_count: int = Field(0, description="Number of sessions in the viewport path")
    fingerprint: str = Field(..., description="Hash of the complete durable viewport signature")


class SessionWorkspaceResponse(BaseModel):
    """Response for the primary session workspace bootstrap payload."""

    session: SessionResponse = Field(..., description="Focused session metadata")
    thread: SessionThreadResponse = Field(..., description="Logical thread continuations for the focused session")
    projection: SessionProjectionResponse = Field(..., description="First page of the stitched lineage projection")
    workspace_revision: SessionWorkspaceRevisionResponse = Field(..., description="Durable viewport freshness revision")
    control_only: bool = Field(
        False,
        description="True when the session has a live managed control path but no transcript source yet.",
    )


class SessionMobileTailResponse(BaseModel):
    """Small bootstrap payload for mobile session reads."""

    session: SessionResponse = Field(..., description="Focused session metadata")
    projection: SessionProjectionResponse = Field(..., description="Tail page of the stitched lineage projection")
    snapshot_event_id: int | str | None = Field(
        None,
        description="Durable event id anchoring older-page fetches: legacy integer or storage-v2 string",
    )
    workspace_revision: SessionWorkspaceRevisionResponse = Field(..., description="Durable viewport freshness revision")
    page_anchor: Optional[str] = Field(
        None,
        description="The anchor this page was read with: tail, or start for a delta after the request cursor",
    )


class SessionEventBody(BaseModel):
    """One event's full tool body, for a row a lite transcript page sent as a preview."""

    id: str = Field(..., description="Event id")
    cursor: str = Field(..., description="The event's transcript cursor, as requested")
    content_text: str | None = None
    tool_name: str | None = None
    tool_input_json: Any = None
    tool_output_text: str | None = None
    tool_presentation: dict[str, Any] | None = None


class SessionEventBodiesResponse(BaseModel):
    """Full tool bodies for events named by their transcript cursors."""

    events: list[SessionEventBody] = Field(default_factory=list)
    missing: list[str] = Field(
        default_factory=list,
        description="Requested cursors that no longer name an event in the current render generation",
    )


class SessionTurn(BaseModel):
    """One user turn: a user message as the transcript shows it."""

    event_id: str = Field(..., description="Event id of the user message row")
    timestamp: datetime
    preview: Optional[str] = Field(None, description="Start of the message text (up to 500 characters, raw)")


class SessionTurnIndexResponse(BaseModel):
    """Every user turn of a session, oldest first, read without loading the transcript."""

    session_id: str
    generation_id: Optional[str] = None
    branch_mode: str
    total_turns: int = Field(..., description="Turns in the session; `turns` holds the newest `limit` of them")
    turns: list[SessionTurn] = Field(default_factory=list)
    objects_indexed: int = Field(..., description="Render objects whose turns came from the catalog")
    objects_decoded: int = Field(..., description="Render objects decoded because they are pending repair or predate the index")


class IngestResponse(BaseModel):
    """Response for ingest endpoint."""

    session_id: str
    events_inserted: int
    events_skipped: int
    session_created: bool


class FiltersResponse(BaseModel):
    """Response for filters endpoint."""

    projects: List[str]
    providers: List[str]
    machines: List[str] = []


class SessionPreferencesUpdateRequest(BaseModel):
    done: bool | None = Field(
        None,
        description="Move a Console session to History (true) or reopen it into Open (false).",
    )
    done_through: datetime | None = Field(
        None,
        description="Optional Console result timestamp observed by the client when marking Done.",
    )
    read_through: datetime | None = Field(
        None,
        description="Result timestamp the client observed; max-writes last_read_at.",
    )
    hidden: bool | None = Field(
        None,
        description="Hide or restore the session in default timeline and search.",
    )
    notification_muted: bool | None = Field(
        None,
        description="When true, suppress Tier 1/2 pushes for this session.",
    )


class SessionPreferencesResponse(UTCBaseModel):
    session_id: str
    done_at: datetime | None = None
    last_read_at: datetime | None = None
    hidden: bool = False
    notification_muted: bool = False


class SessionConfigUpdateRequest(BaseModel):
    model: str | None = Field(
        None,
        max_length=255,
        description="Selected model id for future Console turns, or null to return to the provider CLI default.",
    )
    effort: str | None = Field(
        None,
        max_length=32,
        description="Selected reasoning effort for future Console turns, or null to return to the provider CLI default.",
    )


class SessionConfigResponse(UTCBaseModel):
    session_id: str
    selected_model: str | None = None
    selected_effort: str | None = None


class BackfillSummariesResponse(BaseModel):
    """Response for summary backfill endpoint."""

    status: str = Field(..., description="'started', 'already_running', or 'nothing_to_do'")
    total: int = Field(0, description="Total sessions to process")
    message: str = Field("", description="Human-readable status message")


class BackfillProgressResponse(BaseModel):
    """Response for backfill progress check."""

    running: bool
    backfilled: int = 0
    skipped: int = 0
    errors: int = 0
    remaining: int = 0
    total: int = 0


class MediaBackfillInlineDataUrlsResponse(BaseModel):
    """Response for guarded legacy inline media backfill."""

    dry_run: bool
    scanned_source_lines: int = 0
    candidate_refs: int = 0
    decoded_bytes: int = 0
    stored_objects: int = 0
    refs_upserted: int = 0
    skipped_existing_refs: int = 0
    skipped_budget: int = 0
    skipped_disk_floor: int = 0
    rejected: int = 0
    last_source_line_id: Optional[int] = None
    message: str = ""


class CursorRoleBackfillResponse(BaseModel):
    """Response for one batch of Cursor user-event role re-classification."""

    dry_run: bool
    scanned: int = 0
    re_roleed: int = 0
    unwrapped: int = 0
    last_id: Optional[int] = None
    message: str = ""


class UnrecognizedShape(UTCBaseModel):
    """A transcript record shape the catalog does not classify. Names only, never content."""

    provider: str
    cli_version: str
    shape: str
    count: int
    first_seen_at: datetime
    last_seen_at: datetime


class FidelityAnomaly(UTCBaseModel):
    """A structural representation anomaly observed on a served session projection. Codes only, never content."""

    provider: str
    kind: str
    count: int
    first_seen_at: datetime
    last_seen_at: datetime


class IngestHealthResponse(UTCBaseModel):
    status: str  # "ok" | "stale" | "unknown"
    last_session_at: Optional[datetime] = None
    gap_hours: Optional[float] = None
    threshold_hours: float
    session_count: int
    media_repair_refs: int = 0
    media_repair_bytes: int = 0
    # "unavailable" means this install cannot classify shapes, so an empty list proves nothing.
    shape_canary: str = "unavailable"
    unrecognized_shapes: List[UnrecognizedShape] = Field(default_factory=list)
    fidelity_anomalies: List[FidelityAnomaly] = Field(default_factory=list)
    fidelity_canary_observed: int = 0
    fidelity_canary_overflowed: int = 0


class UsageStatsByProvider(BaseModel):
    provider: str
    sessions: int
    messages: int


class UsageStatsResponse(BaseModel):
    total_sessions: int
    total_messages: int
    date_range: Dict[str, str]
    by_provider: List[UsageStatsByProvider]


class SemanticSearchResponse(BaseModel):
    """Response for semantic search."""

    sessions: List[SessionResponse]
    total: int
    has_real_sessions: bool = True


class RecallContextTurn(BaseModel):
    """One bounded conversation turn surrounding a recall match."""

    model_config = ConfigDict(extra="forbid", strict=True)

    search_event_id: int = Field(ge=1)
    event_id: str = Field(min_length=1)
    source_object_id: str = Field(pattern=r"^[0-9a-f]{64}$")
    record_ordinal: int = Field(ge=0)
    order_time_us: int = Field(ge=0)
    role: Literal["user", "assistant"]
    content_text: str
    tool_name: Optional[str] = None
    content_text_truncated: Optional[Literal[True]] = None
    content_text_full_bytes: Optional[int] = Field(default=None, ge=1)

    @model_validator(mode="after")
    def validate_truncation(self) -> "RecallContextTurn":
        if (self.content_text_truncated is None) != (self.content_text_full_bytes is None):
            raise ValueError("recall context truncation fields must appear together")
        if self.content_text_full_bytes is not None and self.content_text_full_bytes <= len(self.content_text.encode("utf-8")):
            raise ValueError("recall context full byte count must exceed returned content")
        return self


class RecallMatch(BaseModel):
    """Internal ranked recall candidate before it becomes a lean search card."""

    model_config = ConfigDict(extra="forbid")

    session_id: str
    project: Optional[str] = None
    provider: Optional[str] = None
    started_at: Optional[str] = None
    chunk_index: int
    score: float
    evidence: Optional[str] = None
    retrieval_lanes: List[Literal["lexical", "dense"]] = Field(default_factory=list)
    lane_ranks: Dict[str, int] = Field(default_factory=dict)
    event_index_start: Optional[int] = None
    event_index_end: Optional[int] = None
    total_events: int = 0
    matched_role: Optional[Literal["user", "assistant"]] = None
    matched_tool_name: Optional[str] = None
    context: List[RecallContextTurn] = Field(default_factory=list)
    match_event_id: Optional[int] = None
    generation_id: Optional[str] = None
    source_object_id: Optional[str] = None
    record_ordinal: Optional[int] = None
    # Completeness is something a hydrator asserts, never something a match
    # inherits by being constructed. Defaulting to "complete" let the semantic
    # lane — which never reaches the hydrator — report complete evidence beside
    # a null context, so the highest-scoring recall results claimed to be the
    # most trustworthy while carrying nothing at all.
    evidence_status: Literal["complete", "partial", "unavailable", "not_requested"] = "unavailable"
    evidence_reason: Optional[str] = Field(default=None, max_length=300)
    # Internal routing only. A semantic episode locates itself by position in the
    # published ordering rather than by event id; the hydrator needs that, the
    # caller does not, so it never reaches the wire.
    start_order_time_us: Optional[int] = Field(default=None, exclude=True)


class RecallSearchResult(BaseModel):
    """One Google-like recall card: source, stable click target, and raw snippet."""

    model_config = ConfigDict(extra="forbid", strict=True)

    ref: str = Field(pattern=r"^rr1_[A-Za-z0-9_-]{55}$")
    session_id: str
    project: Optional[str] = Field(default=None, max_length=200)
    provider: Optional[str] = Field(default=None, max_length=64)
    started_at: Optional[str] = Field(default=None, max_length=64)
    total_events: int = Field(ge=0)
    matched_role: Optional[Literal["user", "assistant"]] = None
    matched_tool_name: Optional[str] = Field(default=None, max_length=128)
    snippet: Optional[str] = None
    snippet_unavailable_reason: Optional[str] = Field(default=None, max_length=120)
    matched_by: List[Literal["lexical", "dense"]] = Field(min_length=1, max_length=2)

    @model_validator(mode="after")
    def validate_card(self) -> "RecallSearchResult":
        try:
            parsed_session = UUID(self.session_id)
        except ValueError as exc:
            raise ValueError("recall result session_id must be a UUID") from exc
        if str(parsed_session) != self.session_id:
            raise ValueError("recall result session_id must be canonical")
        if len(self.matched_by) != len(set(self.matched_by)):
            raise ValueError("recall result matched_by must be unique")
        if bool(self.snippet) == bool(self.snippet_unavailable_reason):
            raise ValueError("recall result requires either a snippet or an unavailable reason")
        if self.snippet is not None and len(self.snippet.encode("utf-8")) > 320:
            raise ValueError("recall result snippet exceeds 320 UTF-8 bytes")
        return self


class RecallExpandedTurn(BaseModel):
    """One content-bearing turn returned after an agent opens a recall card."""

    model_config = ConfigDict(extra="forbid", strict=True)

    role: Literal["user", "assistant"]
    content_text: str
    is_match: bool
    tool_name: Optional[str] = Field(default=None, max_length=128)
    content_text_truncated: Optional[Literal[True]] = None
    content_text_full_bytes: Optional[int] = Field(default=None, ge=1)

    @model_validator(mode="after")
    def validate_truncation(self) -> "RecallExpandedTurn":
        if (self.content_text_truncated is None) != (self.content_text_full_bytes is None):
            raise ValueError("expanded recall truncation fields must appear together")
        if self.content_text_full_bytes is not None and self.content_text_full_bytes <= len(self.content_text.encode("utf-8")):
            raise ValueError("expanded recall full byte count must exceed returned content")
        return self


class RecallContextResponse(BaseModel):
    """A bounded one-result expansion; full-session reads remain a separate action."""

    model_config = ConfigDict(extra="forbid", strict=True)

    ref: str = Field(pattern=r"^rr1_[A-Za-z0-9_-]{55}$")
    session_id: str
    turns: List[RecallExpandedTurn] = Field(max_length=11)
    total_events: int = Field(ge=0)
    content_byte_budget: int = Field(ge=0, le=8192)
    content_bytes_returned: int = Field(ge=0)
    max_content_bytes_applied: int = Field(ge=1, le=4000)
    evidence_status: Literal["complete", "partial", "unavailable"]
    evidence_reason: Optional[str] = Field(default=None, max_length=300)

    @model_validator(mode="after")
    def validate_context(self) -> "RecallContextResponse":
        if self.content_bytes_returned > self.content_byte_budget:
            raise ValueError("expanded recall exceeds its declared content budget")
        matches = sum(1 for turn in self.turns if turn.is_match)
        if self.evidence_status == "unavailable":
            if self.turns or not self.evidence_reason:
                raise ValueError("unavailable recall context requires no turns and a reason")
        elif matches != 1:
            raise ValueError("available recall context requires exactly one matching turn")
        if self.evidence_status == "complete" and self.evidence_reason is not None:
            raise ValueError("complete recall context cannot carry a failure reason")
        if self.evidence_status == "partial" and not self.evidence_reason:
            raise ValueError("partial recall context requires a reason")
        if len(self.model_dump_json(exclude_none=True).encode("utf-8")) > 12 * 1024:
            raise ValueError("expanded recall response exceeds its serialized ceiling")
        return self


# How many lagging session ids a coverage report names before it summarizes.
# The full list is unbounded and a caller cannot act on thousands of ids; the
# count stays exact either way.
RECALL_COVERAGE_MAX_NAMED_SESSIONS = 25


class RecallCoverage(BaseModel):
    """What the dense lane actually searched, and how far it is proven current.

    This used to assert a totally complete corpus: equality between expected and
    published counts, an empty missing-session list, and a live head inside fixed
    age/size bounds. On an append-only corpus those predicates are false almost
    always -- one session mid-projection made them false for the whole tenant --
    so the dense lane answered nothing during ordinary operation while reporting
    a typed "incomplete corpus" fault that read like corruption.

    Completeness of a moving corpus is freshness, not integrity. So coverage now
    reports a watermark: the corpus is proven current through
    ``complete_through_commit_seq``, with the lag beyond it named explicitly.
    Physical integrity is still absolute -- the four corruption counters below
    stay ``Literal[0]`` and still fail the request closed, because a corrupt or
    unlocatable vector is wrong rather than merely stale.
    """

    model_config = ConfigDict(extra="forbid", strict=True)

    projector: str = Field(min_length=1)
    search_store_id: str
    search_schema_generation: str = Field(min_length=1)
    # The corpus is proven current through this catalog watermark. Everything
    # after it is enumerated by the lag fields rather than hidden.
    complete_through_commit_seq: str = Field(pattern=r"^[0-9]+$")
    complete: bool = Field(description="True when nothing is lagging: the watermark is the catalog head.")
    catalog_lag_count: int = Field(ge=0)
    catalog_indexed_through: str = Field(pattern=r"^[0-9]+$")
    catalog_oldest_lag_at: Optional[str] = None
    catalog_oldest_lag_seconds: Optional[float] = Field(default=None, ge=0, allow_inf_nan=False)
    catalog_commit_seq: str = Field(pattern=r"^[0-9]+$")
    catalog_observed_at: str = Field(min_length=1)
    resident_stale: bool
    expected_sessions: int = Field(ge=0)
    published_sessions: int = Field(ge=0)
    expected_episodes: int = Field(ge=0)
    current_episodes: int = Field(ge=0)
    invalid_vectors: Literal[0]
    unnormalized_vectors: Literal[0]
    unlocatable_episodes: Literal[0]
    episode_count_mismatches: Literal[0]
    # Sessions the resident index knows it is missing. Bounded for legibility;
    # `unpublished_sessions` carries the exact count.
    missing_session_ids: List[str] = Field(default_factory=list, max_length=RECALL_COVERAGE_MAX_NAMED_SESSIONS)
    unpublished_sessions: int = Field(default=0, ge=0)

    @model_validator(mode="after")
    def validate_coverage_shape(self) -> "RecallCoverage":
        """Check that the report is internally consistent, not that it is total.

        Every rule here is about the watermark describing itself honestly. A
        lagging corpus is a valid report; a report that contradicts itself is
        not, because a caller reasons about freshness from these fields alone.
        """

        try:
            parsed_store_id = UUID(self.search_store_id)
        except ValueError as exc:
            raise ValueError("search_store_id must be a canonical UUID") from exc
        if str(parsed_store_id) != self.search_store_id:
            raise ValueError("search_store_id must be a canonical UUID")
        if int(self.complete_through_commit_seq) > int(self.catalog_commit_seq):
            raise ValueError("coverage cannot be proven past the observed catalog watermark")
        if self.complete != (self.catalog_lag_count == 0):
            raise ValueError("complete must mean exactly that nothing is lagging")
        if self.catalog_lag_count == 0:
            if self.catalog_oldest_lag_at is not None or self.catalog_oldest_lag_seconds is not None:
                raise ValueError("zero catalog lag cannot have an oldest lag")
            if self.complete_through_commit_seq != self.catalog_commit_seq or self.catalog_indexed_through != self.catalog_commit_seq:
                raise ValueError("zero catalog lag must be proven through the current catalog watermark")
        elif self.catalog_oldest_lag_at is None or self.catalog_oldest_lag_seconds is None:
            raise ValueError("nonzero catalog lag requires its oldest age")
        if self.published_sessions > self.expected_sessions:
            raise ValueError("published sessions cannot exceed expected sessions")
        # More current than expected episodes is lag, not a contradiction: the
        # projector writes a session's vectors in batches before it publishes
        # the session's expected count, and a re-cut session keeps its old
        # vectors until they are replaced. searchd's payload accepts it
        # (agents_search._EmbeddingCoveragePayload); rejecting it here turned
        # recall into a 500 while an overloaded embedder caught up.
        if self.unpublished_sessions != self.expected_sessions - self.published_sessions:
            raise ValueError("unpublished session count must match the publication shortfall")
        if len(self.missing_session_ids) > self.unpublished_sessions:
            raise ValueError("coverage cannot name more missing sessions than are unpublished")
        return self


class RecallLaneFailure(BaseModel):
    """A lane that was requested, could not run, and cost only its own results."""

    model_config = ConfigDict(extra="forbid", strict=True)

    lane: Literal["lexical", "dense"]
    status_code: int = Field(ge=400, le=599)
    code: str = Field(min_length=1, max_length=64)
    message: str = Field(min_length=1, max_length=300)
    reason: Optional[str] = Field(default=None, max_length=300)


class RecallCoverageSummary(BaseModel):
    """Coverage facts needed to judge a search result or miss."""

    model_config = ConfigDict(extra="forbid", strict=True)

    complete: bool
    lagging_sessions: int = Field(ge=0)
    indexed_sessions: Optional[int] = Field(default=None, ge=0)
    expected_sessions: Optional[int] = Field(default=None, ge=0)
    unpublished_sessions: int = Field(ge=0)
    oldest_lag_seconds: Optional[float] = Field(default=None, ge=0, allow_inf_nan=False)

    @model_validator(mode="after")
    def validate_summary(self) -> "RecallCoverageSummary":
        if self.complete != (self.lagging_sessions == 0):
            raise ValueError("recall coverage completeness must match lagging_sessions")
        if (self.lagging_sessions == 0) != (self.oldest_lag_seconds is None):
            raise ValueError("recall coverage lag age must appear exactly when sessions lag")
        if (self.indexed_sessions is None) != (self.expected_sessions is None):
            raise ValueError("recall coverage counts must appear together")
        if self.expected_sessions is not None and self.expected_sessions != self.indexed_sessions + self.lagging_sessions:
            raise ValueError("recall coverage counts must include projector lag")
        return self

    @model_serializer(mode="wrap")
    def keep_lag_age(self, handler):
        """Emit `oldest_lag_seconds` as null when nothing lags.

        /recall serializes with exclude_none, which dropped the key exactly
        when the index was caught up. Callers judge a miss by these four keys,
        so a fully current index read as malformed coverage.
        """

        data = handler(self)
        if isinstance(data, dict):
            data.setdefault("oldest_lag_seconds", self.oldest_lag_seconds)
        return data


class RecallResponse(BaseModel):
    """Lean search cards; callers expand one card through recall/context."""

    model_config = ConfigDict(extra="forbid")

    results: List[RecallSearchResult] = Field(max_length=10)
    total: int = Field(ge=0, le=10)
    lanes: List[Literal["lexical", "dense"]] = Field(
        default_factory=list,
        description=(
            "Retrieval lanes that actually ran for this request. A dead lane went "
            "unnoticed for days because a response could not say which lanes "
            "produced it; this makes that visible to the caller."
        ),
    )
    degraded: List[RecallLaneFailure] = Field(
        default_factory=list,
        description=(
            "Lanes that were requested but could not run. Present so a partial "
            "answer is never mistaken for a complete one: `lanes` says what "
            "produced these results, `degraded` says what is missing and why."
        ),
    )
    partial: List[RecallLaneFailure] = Field(
        default_factory=list,
        description=(
            "Lanes that served results but did not reach every match, such as a "
            "keyword walk cut short at its deadline (code `search_cut_short`). "
            "These results are the best of what the lane reached, so an empty or "
            "short answer is not proof of absence; retrying may find more."
        ),
    )
    coverage: Optional[RecallCoverageSummary] = None
    coverage_unavailable_reason: Optional[str] = Field(default=None, max_length=300)

    @model_validator(mode="after")
    def validate_recall_contract(self) -> "RecallResponse":
        if self.total != len(self.results):
            raise ValueError("recall total must equal the number of results")
        if len({result.ref for result in self.results}) != len(self.results):
            raise ValueError("recall result refs must be unique")
        if len({result.session_id for result in self.results}) != len(self.results):
            raise ValueError("recall results must contain at most one card per session")
        if not self.lanes or len(self.lanes) != len(set(self.lanes)):
            raise ValueError("recall lanes must be a non-empty unique list")

        lane_set = set(self.lanes)
        degraded_lanes = [failure.lane for failure in self.degraded]
        if len(degraded_lanes) != len(set(degraded_lanes)):
            raise ValueError("recall cannot report the same lane failing twice")
        if lane_set & set(degraded_lanes):
            raise ValueError("a lane cannot both serve results and be reported as degraded")
        partial_lanes = [note.lane for note in self.partial]
        if len(partial_lanes) != len(set(partial_lanes)) or not set(partial_lanes) <= lane_set:
            raise ValueError("a partial lane must be a served lane, reported once")
        if "dense" in lane_set and self.coverage is None and self.coverage_unavailable_reason is None:
            raise ValueError("dense recall requires a corpus-coverage summary or unavailable reason")
        if self.coverage is not None and self.coverage_unavailable_reason is not None:
            raise ValueError("recall coverage cannot be both present and unavailable")
        # Coverage describes the projector backing the served lane. Lexical
        # rebuild lag must be exposed too, or an empty response reads as history
        # absence while the disposable search store is still catching up.

        for result in self.results:
            if not set(result.matched_by).issubset(lane_set):
                raise ValueError("recall result lane attribution is inconsistent")
        if len(self.model_dump_json(exclude_none=True).encode("utf-8")) > 12 * 1024:
            raise ValueError("recall search response exceeds its serialized ceiling")
        return self


class CleanupRequest(BaseModel):
    """Request for test cleanup."""

    project_patterns: List[str] = Field(
        ...,
        description="LIKE patterns to match (e.g., 'test-%', 'ratelimit-%')",
    )


class CleanupResponse(BaseModel):
    """Response for test cleanup."""

    deleted: int


# ---------------------------------------------------------------------------
# Builders
# ---------------------------------------------------------------------------


def normalize_utc_datetime(value: datetime | None) -> datetime | None:
    if value is None:
        return None
    if value.tzinfo is None:
        return value.replace(tzinfo=timezone.utc)
    return value.astimezone(timezone.utc)


def build_session_transcript_preview_response(
    preview: TranscriptPreview | None,
    *,
    last_activity_at: datetime | None = None,
    now: datetime | None = None,
) -> SessionTranscriptPreviewResponse | None:
    if preview is None:
        return None
    preview_at = normalize_utc(preview.timestamp)
    now_utc = normalize_utc(now) or datetime.now(timezone.utc)
    if preview.provisional_complete:
        max_age = PROVISIONAL_TRANSCRIPT_COMPLETE_FRESHNESS
    else:
        max_age = PROVISIONAL_TRANSCRIPT_PARTIAL_FRESHNESS
    durable_activity_at = normalize_utc(last_activity_at)
    is_stale = False
    stale_reason = None
    if preview_at is None:
        is_stale = True
        stale_reason = "missing_preview_timestamp"
    elif durable_activity_at is not None and durable_activity_at > preview_at:
        is_stale = True
        stale_reason = "superseded_by_durable"
    elif preview.event_origin == "live_provisional" and now_utc - preview_at > max_age:
        is_stale = True
        stale_reason = "freshness_window_expired"
    return SessionTranscriptPreviewResponse(
        event_id=preview.event_id,
        text=preview.text,
        role=preview.role,
        tool_name=preview.tool_name,
        tool_input_json=preview.tool_input_json,
        tool_output_text=preview.tool_output_text,
        tool_call_id=preview.tool_call_id,
        tool_call_state=preview.tool_call_state,
        **(call_text_for(preview.tool_name, preview.tool_input_json) if preview.tool_name else {}),
        kind=preview.kind,
        event_origin=preview.event_origin,
        timestamp=preview.timestamp,
        is_provisional=preview.event_origin == "live_provisional",
        is_complete=preview.provisional_complete,
        content_cursor=preview.provisional_cursor,
        is_stale=is_stale,
        stale_reason=stale_reason,
    )


def latest_live_launch_readiness(session_ids, *, now: datetime | None = None) -> dict[UUID, LiveLaunchReadinessView]:
    from zerg import database as database_module

    if not session_ids or not database_module.live_store_configured():
        return {}
    from zerg.services.catalog_facts import hydrate_catalog_row
    from zerg.services.catalog_facts import session_facts_map

    cutoff = normalize_utc(now) or datetime.now(timezone.utc)
    facts_by_session = session_facts_map([str(session_id) for session_id in session_ids])
    result: dict[UUID, LiveLaunchReadinessView] = {}
    for session_id, facts in facts_by_session.items():
        row = hydrate_catalog_row(LiveLaunchReadiness, facts.get("readiness"))
        if row is None:
            continue
        expires_at = normalize_utc(row.expires_at)
        if expires_at is not None and expires_at <= cutoff:
            continue
        result[UUID(session_id)] = project_live_launch_readiness(row)
    return result


def build_live_launch_placeholder_response(
    launch_readiness: LiveLaunchReadinessView,
    *,
    now: datetime | None = None,
    transcript_preview: TranscriptPreview | None = None,
) -> SessionResponse:
    """Build a read-only first-paint session response before archive convergence."""

    current_now = normalize_utc(now) or datetime.now(timezone.utc)
    started_at = normalize_utc(launch_readiness.created_at) or normalize_utc(launch_readiness.updated_at) or current_now
    provider = (launch_readiness.provider or "unknown").strip() or "unknown"
    provider_label = provider_display_name(provider, fallback="session")
    machine_label = (launch_readiness.device_id or "").strip() or "the machine"
    project = (launch_readiness.project or "").strip() or None
    title = project or f"{provider} launch"
    session_id = str(launch_readiness.session_id)
    capability_label = "Launching"
    capability_detail = f"Setting up {provider_label} on {machine_label}."
    composer_disabled_reason = f"Setting up {provider_label}."
    if launch_readiness.launch_state == "live":
        capability_detail = f"Connecting to {provider_label} on {machine_label}."
        composer_disabled_reason = f"Connecting to {provider_label}."
    elif launch_readiness.launch_state in {"launch_failed", "launch_orphaned"}:
        capability_label = "Launch failed"
        capability_detail = launch_readiness.launch_error_message or "The session did not start."
        composer_disabled_reason = "Launch failed."
    capabilities = SessionCapabilitiesResponse(
        live_control_available=False,
        host_reattach_available=False,
        reply_to_live_session_available=False,
        can_follow_up=False,
        can_steer_active_turn=False,
        display_label=capability_label,
        display_detail=capability_detail,
        display_tone="accent",
        input_mode="read_only",
        default_input_intent="none",
        composer_enabled=False,
        composer_disabled_reason=composer_disabled_reason,
        send_disabled_reason="read_only",
        control_label="search-only",
        observe_only=True,
        search_only=False,
        staleness_reason="launch_pending",
        can_send_input=False,
        can_interrupt=False,
        can_terminate=False,
        can_tail_output=False,
        can_resume=False,
        attach_images=False,
    )
    transcript_preview_response = build_session_transcript_preview_response(
        transcript_preview,
        last_activity_at=started_at,
        now=current_now,
    )
    placeholder_kernel_capabilities = KernelSessionCapabilities(
        session_id=session_id,
        thread_id=None,
        run_id=None,
        connection_id=None,
        control_plane=None,
        connection_state=None,
        control_label="imported",
        live_control_available=False,
        host_reattach_available=False,
        observe_only=False,
        search_only=False,
        can_send_input=False,
        can_interrupt=False,
        can_terminate=False,
        can_tail_output=False,
        can_resume=False,
        staleness_reason="launch_pending",
    )
    placeholder_liveness = build_session_liveness_facts(
        runtime_view=None,
        capabilities=placeholder_kernel_capabilities,
        last_activity_at=started_at,
        now=current_now,
    )
    session_state = build_session_state_facts(
        session=SimpleNamespace(
            started_at=started_at,
            ended_at=None,
            launch_surface="web",
            transcript_revision=0,
        ),
        runtime_view=None,
        capabilities=placeholder_kernel_capabilities,
        liveness=placeholder_liveness,
        launch_state=launch_readiness.launch_state,
        launch_error_code=launch_readiness.launch_error_code,
        launch_error_message=launch_readiness.launch_error_message,
        execution_lifetime=launch_readiness.execution_lifetime,
        last_activity_at=started_at,
        archive_state="pending",
        now=current_now,
    )
    runtime_display = build_compat_runtime_display_response(
        session_state=session_state,
        pause_request=None,
        now=current_now,
    )
    capabilities = project_compat_capabilities_from_state(capabilities, session_state, provider=provider)
    return SessionResponse(
        id=session_id,
        provider=provider,
        project=project,
        device_id=launch_readiness.device_id,
        environment="development",
        cwd=None,
        git_repo=None,
        git_branch=None,
        started_at=started_at,
        ended_at=None,
        user_messages=0,
        assistant_messages=0,
        tool_calls=0,
        last_activity_at=started_at,
        timeline_anchor_at=normalize_utc(launch_readiness.updated_at) or started_at,
        runtime_phase=runtime_display.state.value if runtime_display.state is not None else None,
        phase_started_at=started_at,
        last_progress_at=normalize_utc(launch_readiness.updated_at) or started_at,
        runtime_source="live_launch_readiness",
        terminal_state=None,
        runtime_version=None,
        status=("working" if runtime_display.is_executing else "idle" if runtime_display.is_idle else None),
        presence_state=runtime_display.state.value if runtime_display.state is not None else None,
        presence_tool=None,
        presence_updated_at=normalize_utc(launch_readiness.updated_at) or started_at,
        last_live_at=normalize_utc(launch_readiness.updated_at) or started_at,
        display_phase=runtime_display.phase_label,
        active_tool=runtime_display.compact_tool_label,
        confidence="live" if runtime_display.activity_recency == ActivityRecency.LIVE else None,
        summary=None,
        summary_title=None,
        anchor_title=None,
        timeline_title=title,
        summary_status="unavailable",
        first_user_message=None,
        match_event_id=None,
        match_snippet=None,
        match_role=None,
        match_score=None,
        thread_root_session_id=session_id,
        thread_head_session_id=session_id,
        thread_continuation_count=0,
        continued_from_session_id=None,
        continuation_kind=None,
        origin_label="Longhouse launch",
        home_label=launch_readiness.machine_id or launch_readiness.device_id,
        branched_from_event_id=None,
        is_writable_head=True,
        is_sidechain=False,
        control=SessionControlResponse(),
        capabilities=capabilities,
        session_state=session_state,
        runtime_display=runtime_display,
        transcript_preview=transcript_preview_response,
        timeline_card=build_session_timeline_card_response(session_state=session_state),
        execution_lifetime=launch_readiness.execution_lifetime,
    )


def is_session_closed(session: AgentSession) -> bool:
    """Whether the durable session itself was explicitly closed.

    ``ended_at`` is historical run/transcript evidence and is intentionally not
    disposition truth: managed sessions can end a process and later resume the
    same session.  Only an explicit session-level terminal state closes it.
    """
    if normalize_utc(getattr(session, "closed_at", None)) is not None:
        return True
    terminal_state = (getattr(session, "terminal_state", "") or "").strip().lower()
    return terminal_state in EXPLICIT_CLOSED_TERMINAL_STATES


def build_tool_call_state_map(
    events: list[AgentEvent],
    *,
    session_closed: bool,
    now: datetime | None = None,
) -> dict[int, ToolCallState]:
    """Project per-event tool-call lifecycle from a list of events.

    Returns a map of assistant-tool-call event_id → ToolCallState. Result events
    and non-tool events are not included; clients consume the call event's
    tool_call_state. Pairing mirrors the iOS/web rule: by tool_call_id when
    present, FIFO otherwise. A call without a paired result is "dropped" if
    the session is closed (lifecycle terminal or ended_at stamped) or the call
    is older than ``DROPPED_TOOL_AGE``; otherwise "running". A paired call is
    "completed". The events list must include the assistant tool-call rows being
    rendered plus any matching result rows needed to classify those calls; it
    should not be the full session ledger on first-paint paths.
    """
    now_utc = normalize_utc(now) or datetime.now(timezone.utc)
    threshold = now_utc - DROPPED_TOOL_AGE

    by_call_id: dict[str, AgentEvent] = {}
    fifo_pending: list[AgentEvent] = []
    paired_call_ids: set[int] = set()

    for event in events:
        role = (event.role or "").strip().lower()
        if role == "assistant" and event.tool_name:
            if event.tool_call_id:
                by_call_id[event.tool_call_id] = event
            else:
                fifo_pending.append(event)
        elif role == "tool":
            matched: AgentEvent | None = None
            if event.tool_call_id:
                matched = by_call_id.pop(event.tool_call_id, None)
            elif fifo_pending:
                matched = fifo_pending.pop(0)
            if matched is not None:
                paired_call_ids.add(int(matched.id))

    result: dict[int, ToolCallState] = {}
    for event in events:
        role = (event.role or "").strip().lower()
        if role != "assistant" or not event.tool_name:
            continue
        if int(event.id) in paired_call_ids:
            result[int(event.id)] = ToolCallState.COMPLETED
            continue
        if session_closed:
            result[int(event.id)] = ToolCallState.DROPPED
            continue
        call_at = normalize_utc(event.timestamp)
        if call_at is not None and call_at < threshold:
            result[int(event.id)] = ToolCallState.DROPPED
        else:
            result[int(event.id)] = ToolCallState.RUNNING
    return result


def format_age(dt: datetime) -> str:
    """Format a datetime as human-readable relative time."""
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    now = datetime.now(timezone.utc)
    delta = now - dt

    seconds = int(delta.total_seconds())
    if seconds < 0:
        return "just now"
    if seconds < 60:
        return "just now"
    if seconds < 3600:
        minutes = seconds // 60
        return f"{minutes}m ago"
    if seconds < 86400:
        hours = seconds // 3600
        return f"{hours}h ago"
    days = seconds // 86400
    if days == 1:
        return "yesterday"
    if days < 7:
        return f"{days}d ago"
    weeks = days // 7
    if weeks == 1:
        return "1w ago"
    return f"{weeks}w ago"
