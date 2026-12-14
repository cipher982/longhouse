"""Canonical orthogonal session-state facts and presentation.

This module is the semantic seam between today's legacy SQLite rows and the
future catalogd facts store.  It accepts already-loaded observations and
capabilities, projects one versioned facts object, and derives presentation
without consuming another presentation object.

See ``docs/specs/runtime-display-contract.md``.
"""

from __future__ import annotations

import hashlib
import json
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Any
from typing import Literal

from pydantic import Field
from pydantic import model_validator

from zerg.managed_phase_contract import working_raw_phases
from zerg.provider_contract.session_state_vocabulary import FrozenModel
from zerg.provider_contract.session_state_vocabulary import SessionHostFacts  # noqa: F401  (re-exported)
from zerg.provider_contract.session_state_vocabulary import SessionTranscriptFacts
from zerg.provider_contract.session_state_vocabulary import TranscriptConvergence  # noqa: F401  (re-exported)
from zerg.provider_contract.session_state_vocabulary import _clean
from zerg.provider_contract.session_state_vocabulary import _transcript
from zerg.provider_contract.session_state_vocabulary import project_transcript_facts  # noqa: F401  (re-exported)
from zerg.services.agents.kernel_capabilities import KernelSessionCapabilities
from zerg.services.console_control_projection import project_console_control
from zerg.services.delegation_words import counted_kinds
from zerg.services.provider_failure import failure_class_of_code
from zerg.services.provider_failure import failure_headline
from zerg.services.session_liveness_facts import SessionLivenessFacts
from zerg.services.session_liveness_facts import build_session_liveness_facts
from zerg.services.session_runtime import FAILED_RUN_END_REASONS
from zerg.services.session_runtime import RUN_TERMINAL_STATES
from zerg.services.session_runtime import SessionRuntimeView
from zerg.services.tool_presentation import tool_status_phrase
from zerg.utils.time import normalize_utc

STATE_CONTRACT_VERSION = 4
PRESENTATION_POLICY_VERSION = 9

PRIMARY_PRESENTATION_KEYS: tuple[str, ...] = (
    "closed",
    "launch_failed",
    "starting",
    "needs_answer",
    "needs_approval",
    "compacting",
    "thinking",
    "executing",
    "stalled",
    "delegated_work",
    "provider_auth_required",
    "provider_model_unavailable",
    "provider_error",
    "idle",
    "ended",
    "ready",
    "no_recent_activity",
    "imported",
    "activity_unknown",
)
ACCESS_PRESENTATION_KEYS: tuple[str, ...] = (
    "live_control",
    "reattach",
    "control_degraded",
    "control_disconnected",
    "control_unknown",
    "read_only",
    "observe_only",
    "search_only",
    # Console dispatches turns through the Machine Agent and holds no lease, so
    # it answers "can Longhouse send here?" with the typed start_turn blocker
    # rather than borrowing the Helm lease vocabulary.
    "closed",
    "machine_offline",
    "console_no_turn_path",
    "console_no_target",
)
TRANSCRIPT_PRESENTATION_KEYS: tuple[str, ...] = ("transcript_lagging",)
# presentation.signal.state: the attention axis every client draws.
SIGNAL_STATES: tuple[str, ...] = ("attention", "working", "quiet", "unknown", "closed")


def session_state_contract_manifest() -> dict[str, Any]:
    """Return the small stable manifest clients compare during deep health."""

    payload: dict[str, Any] = {
        "state_contract_version": STATE_CONTRACT_VERSION,
        "presentation_policy_version": PRESENTATION_POLICY_VERSION,
        "presentation_keys": {
            "primary": list(PRIMARY_PRESENTATION_KEYS),
            "access": list(ACCESS_PRESENTATION_KEYS),
            "transcript": list(TRANSCRIPT_PRESENTATION_KEYS),
            "signal": list(SIGNAL_STATES),
        },
    }
    encoded = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return {**payload, "fingerprint": hashlib.sha256(encoded).hexdigest()}


ActivityState = Literal["thinking", "executing", "quiescent", "blocked", "stalled", "unknown"]
RunLifecycle = Literal["starting", "running", "ended", "unknown"]
ConnectionState = Literal["connected", "degraded", "disconnected", "unknown", "not_applicable"]
ActionState = Literal["available", "unavailable", "unknown"]
SessionMode = Literal["shadow", "helm", "console", "unknown"]
# Which tier of the timeline a session belongs to. "open" is what the user
# would say they have going right now; everything else is history.
WorkingSet = Literal["open", "history"]

# Copy for an activity observation whose freshness window has passed. The
# label names the observation and lets the client render its age from
# `observed_at`; it deliberately does not assert a current state. "Idle for 3h"
# would claim an uninterrupted span nobody observed, and the older
# "No recent activity (last: idle)" leaked this raw enum into a sentence that
# said nothing a reader could act on.
_WORKING_RAW_KINDS = working_raw_phases()
_LAST_SEEN_LABEL: dict[str, str] = {
    "thinking": "Last observed thinking",
    "running": "Last observed running a tool",
    "compacting": "Last observed compacting context",
    "idle": "Last observed idle",
    "needs_user": "Last observed idle",
    "blocked": "Last observed blocked",
    "stalled": "Last observed stalled",
}
# A managed Helm session sees every turn start through hooks/channel, so an
# idle/needs_user observation going stale is not the same kind of gap as
# thinking/running/blocked going stale: nothing can have changed without
# Longhouse observing it, as long as the control lease or terminal attachment
# is still fresh. Only these two raw kinds get that treatment.
_HELM_PERSISTENT_IDLE_KINDS = frozenset({"idle", "needs_user"})
_ENDED_RUNTIME_STATES = {"session_ended", "process_gone", *RUN_TERMINAL_STATES}
_ACTIVITY_MAP: dict[str, ActivityState] = {
    "thinking": "thinking",
    "running": "executing",
    # The provider is summarising its own context, inside the turn: the loop is
    # working and steerable as when thinking. Only the label says which.
    "compacting": "thinking",
    "idle": "quiescent",
    "needs_user": "quiescent",
    # See `_ACTIVITY_STATE` in the live projector: a block states that the
    # provider is waiting, never that the user owes an answer.
    "blocked": "quiescent",
    "stalled": "stalled",
}


_FrozenModel = FrozenModel


class SessionDispositionFacts(_FrozenModel):
    state: Literal["open", "closed"]
    closed_at: datetime | None = None
    close_reason: str | None = None


class SessionRunFacts(_FrozenModel):
    id: str | None = None
    lifecycle: RunLifecycle
    started_at: datetime | None = None
    ended_at: datetime | None = None
    end_reason: str | None = None


class SessionLaunchFacts(_FrozenModel):
    state: Literal["pending", "dispatched", "failed", "adopted", "abandoned"]
    error_code: str | None = None
    error_message: str | None = None


class SessionActivityFacts(_FrozenModel):
    state: ActivityState
    raw_kind: str | None = None
    tool: str | None = None
    source: str | None = None
    observed_at: datetime | None = None
    valid_until: datetime | None = None


DelegationState = Literal["pending", "none", "unknown"]


class SessionDelegationProgress(_FrozenModel):
    """Provider-reported task progress, distinct from archive counters and rates."""

    observed_at: datetime | None = None
    status: str | None = None
    current_tool: str | None = None
    last_intent: str | None = None
    tool_count: int | None = None
    requests: int | None = None
    tokens: int | None = None
    context_tokens: int | None = None
    context_window: int | None = None
    duration_ms: int | None = None
    #: The task's current step in words, decided here so every client shows
    #: the same line: the provider's own intent, else the status phrase for
    #: its current tool ("Running a command"), else "Thinking". Always
    #: derived from the fields beside it, never trusted from the input: stored
    #: progress is merged and revalidated, so a carried label would freeze.
    step_label: str | None = None

    @model_validator(mode="before")
    @classmethod
    def _derive_step_label(cls, data: Any) -> Any:
        if not isinstance(data, dict):
            return data
        last_intent = data.get("last_intent")
        current_tool = data.get("current_tool")
        status = data.get("status")
        label = (_clean(last_intent) if isinstance(last_intent, str) else None) or (
            tool_status_phrase(current_tool) if isinstance(current_tool, str) else None
        )
        if label is None and isinstance(status, str) and status.strip().lower() == "thinking":
            label = "Thinking"
        return {**data, "step_label": label}


class SessionDelegationTaskResponse(_FrozenModel):
    """A provider task, with archive enrichment only through exact lineage."""

    id: str
    kind: str
    status: str
    description: str | None = None
    agent_type: str | None = None
    model: str | None = None
    is_fork: bool | None = None
    parent_agent_id: str | None = None
    spawn_depth: int | None = None
    first_observed_at: datetime | None = None
    started_at: datetime | None = None
    last_activity_at: datetime | None = None
    session_id: str | None = None
    user_messages: int | None = None
    assistant_messages: int | None = None
    tool_calls: int | None = None
    registered_at: datetime | None = None
    last_live_observed_at: datetime | None = None
    internal: bool | None = None
    native_progress: SessionDelegationProgress | None = None
    ended_at: datetime | None = None


class SessionDelegationFacts(_FrozenModel):
    """Work this session handed to another worker, or that runs beside it.

    Its own axis rather than a field on activity, because the two have
    different lifetimes by nature: activity is per-tool and expires in 90-600s
    (config/managed_phase_contract.json), while a background agent can outlive
    several turns. The activity head is last-write-wins by construction, so a
    registry written at Stop would be destroyed by the next parent PreToolUse.

    `unknown` is the honest default: nothing observed is not "nothing running".
    `none` is a positive observation that the provider's task registry was
    reachable and empty.
    """

    state: DelegationState = "unknown"
    count: int = 0
    #: Task-type label -> how many are in flight, e.g. {"subagent": 1}.
    kinds: dict[str, int] = Field(default_factory=dict)
    #: None means aggregate-only evidence, not an empty named registry.
    items: list[SessionDelegationTaskResponse] | None = None
    #: Provider-reported terminal jobs; never contributes to active count/kinds.
    recent_items: list[SessionDelegationTaskResponse] | None = None
    #: The producer says the session's own loop is blocked until this work
    #: reports back (an open Antigravity prompt waiting on its workers), rather
    #: than the work running beside a loop that is still busy.
    blocks_parent: bool = False
    source: str | None = None
    observed_at: datetime | None = None
    valid_until: datetime | None = None
    #: The background line clients show verbatim ("2 commands running (1 left
    #: by a finished agent)"), counted like the session's label. Past
    #: `valid_until` it is the last report, not a current one.
    summary: str | None = None


class SessionToolCall(_FrozenModel):
    """One tool call running in the current turn."""

    tool_call_id: str
    #: Raw provider tool name.
    tool: str
    #: Present-tense phrase for the tool ("Running a command").
    status: str
    #: What the call is for, in the transcript's own words (the provider's
    #: stated intent, else a label derived from its arguments). None when the
    #: call says nothing beyond its tool.
    headline: str | None = None
    started_at: datetime | None = None


class ProviderFailureFacts(_FrozenModel):
    """The newest model step failed on the provider's side, and nothing has succeeded since.

    Read from the transcript (a `step.api_error` fact newer than the newest
    successful step), so it covers a Helm or Shadow session whose provider
    stays open after the failure as well as a Console turn. `failure_class` is
    `zerg.services.provider_failure.classify_provider_failure` of the
    provider's own words.
    """

    failure_class: str
    observed_at: datetime | None = None


class SessionTurnFacts(_FrozenModel):
    """The turn in progress, read from the stored transcript.

    Served so clients stop deriving it from whatever transcript page they
    loaded. `started_at` is the newest real user input (a prompt typed in the
    terminal or sent from Longhouse, once the transcript holds it), or the
    background-task notification that woke the model after its turn ended.
    `active_call_count` counts this turn's tool calls with no result that the
    model has not moved past; None means unknown (history sealed before the
    server tracked it), never zero. It is transcript evidence: it lags the
    live activity axis by one ship, and clients read it only while the
    activity axis says the session is working.
    """

    started_at: datetime | None = None
    active_call_count: int | None = None
    #: The oldest running call, when any is running.
    lead_call: SessionToolCall | None = None


class SessionActionAvailability(_FrozenModel):
    state: ActionState
    reason: str | None = None


class SessionControlActions(_FrozenModel):
    start_turn: SessionActionAvailability = Field(
        default_factory=lambda: SessionActionAvailability(state="unavailable", reason="not_console")
    )
    send_input: SessionActionAvailability
    interrupt: SessionActionAvailability
    terminate: SessionActionAvailability
    reattach: SessionActionAvailability
    resume: SessionActionAvailability
    #: Whether this session can be branched into a new Console session on the
    #: same machine. Strictly narrower than `resume`: the provider must also be
    #: able to fork a thread, and the parent's approvals must be positively
    #: known to be ones a branch can carry. Served as one fact so the button and
    #: the endpoint cannot disagree about what is offerable.
    branch: SessionActionAvailability = Field(
        default_factory=lambda: SessionActionAvailability(state="unavailable", reason="not_supported")
    )


class SessionControlFacts(_FrozenModel):
    ownership: Literal["owned", "unowned"]
    connection: ConnectionState
    connection_id: int | str | None = None
    lease_generation: str | None = None
    control_plane: str | None = None
    # Is a human terminal attached to this session right now?
    #
    # A separate axis from `connection`, and the one that matches how people
    # count their own work: users count open terminals, not control grants.
    # Capability must never promote a row on its own — control liveness
    # outlives terminals, which is how dead sessions used to pin themselves to
    # the top of the timeline. None means the provider cannot observe
    # attachment; that is not the same as observing nothing attached.
    terminal_attached: bool | None = None
    observed_at: datetime | None = None
    valid_until: datetime | None = None
    actions: SessionControlActions


class SessionPendingInteractionFacts(_FrozenModel):
    id: str
    kind: Literal["question", "permission", "approval"]
    opened_at: datetime | None = None
    resolved_at: datetime | None = None
    provider_request_id: str | None = None
    can_respond: bool = False


class SessionPresentationLabel(_FrozenModel):
    key: str
    label: str
    tone: str
    observed_at: datetime | None = None
    #: The main loop's own state without the background work riding beside it
    #: ("Thinking" where `label` reads "Thinking · 3 subagents"). Set only when
    #: the two differ, for a surface that shows background work on its own line.
    main_label: str | None = None


SignalState = Literal["attention", "working", "quiet", "unknown", "closed"]


class SessionPresentationSignal(_FrozenModel):
    """The one attention axis every client draws: row dot, rail, menu bar.

    Decided here from the primary label, so a client never re-derives it from
    activity, tone or keys. `valid_until` is the instant the claim's evidence
    lapses; past it a reader shows `unknown` without waiting for a new frame.
    Absent means the claim has no clock (a question, a closed session, idle).
    """

    state: SignalState
    valid_until: datetime | None = None


class SessionPresentation(_FrozenModel):
    primary: SessionPresentationLabel | None = None
    signal: SessionPresentationSignal = Field(default_factory=lambda: SessionPresentationSignal(state="unknown"))
    access: SessionPresentationLabel | None = None
    transcript: SessionPresentationLabel | None = None


class SessionStateFacts(_FrozenModel):
    state_contract_version: int = Field(STATE_CONTRACT_VERSION, frozen=True)
    presentation_policy_version: int = Field(PRESENTATION_POLICY_VERSION, frozen=True)
    mode: SessionMode
    disposition: SessionDispositionFacts
    launch: SessionLaunchFacts | None = None
    run: SessionRunFacts | None = None
    activity: SessionActivityFacts
    delegation: SessionDelegationFacts = Field(default_factory=SessionDelegationFacts)
    turn: SessionTurnFacts = Field(default_factory=SessionTurnFacts)
    control: SessionControlFacts
    pending_interaction: SessionPendingInteractionFacts | None = None
    transcript: SessionTranscriptFacts
    host: SessionHostFacts
    working_set: WorkingSet = "history"
    # Console unread acknowledgement + explicit desk-close (done_at).
    # last_result_at/outcome mirror the session row's terminal Console-turn
    # stamp; unread is derived here (result newer than last_read_at while open),
    # never stored. Shadow/Helm sessions never stamp a result, so they are never
    # unread. done_at records when the owner moved a Console session to History.
    unread: bool = False
    last_result_at: datetime | None = None
    last_result_outcome: str | None = None
    done_at: datetime | None = None
    # When the owner last sent input from a composer; History sorts by it.
    # Unknown is null, never inferred.
    last_user_input_at: datetime | None = None
    presentation: SessionPresentation
    commit_seq: int | None = None

    @property
    def has_answerable_pending_interaction(self) -> bool:
        interaction = self.pending_interaction
        primary = self.presentation.primary
        return (
            interaction is not None
            and interaction.can_respond
            and primary is not None
            and primary.key in {"needs_answer", "needs_approval"}
        )


def _now(value: datetime | None) -> datetime:
    return normalize_utc(value) or datetime.now(timezone.utc)


def _mode(
    *,
    session: Any,
    execution_lifetime: str | None,
    capabilities: KernelSessionCapabilities,
) -> SessionMode:
    raw_surface = getattr(session, "launch_surface", None)
    origin_kind = _clean(getattr(session, "origin_kind", None))
    raw_execution_home = getattr(session, "execution_home", None)
    surface = _clean(getattr(raw_surface, "value", raw_surface))
    execution_home = _clean(getattr(raw_execution_home, "value", raw_execution_home))
    if origin_kind == "console" or execution_lifetime == "one_shot" or surface in {"web", "ios", "api"}:
        return "console"
    if capabilities.observe_only:
        return "shadow"
    if (
        execution_lifetime == "live_control"
        or execution_home == "managed_local"
        or capabilities.control_owned
        or capabilities.live_control_available
        or capabilities.host_reattach_available
    ):
        return "helm"
    if execution_home in {None, "local", "imported", "unmanaged", "unmanaged_local"}:
        return "shadow"
    return "unknown"


def _disposition(*, session: Any, runtime_view: SessionRuntimeView | None) -> SessionDispositionFacts:
    closed_at = normalize_utc(getattr(session, "closed_at", None))
    close_reason = _clean(getattr(session, "close_reason", None))
    if closed_at is not None:
        return SessionDispositionFacts(state="closed", closed_at=closed_at, close_reason=close_reason or "user_closed")
    terminal = _clean(runtime_view.terminal_state if runtime_view is not None else None)
    if terminal == "user_closed":
        terminal_at = normalize_utc(getattr(runtime_view, "timeline_anchor_at", None))
        return SessionDispositionFacts(state="closed", closed_at=terminal_at, close_reason="user_closed")
    return SessionDispositionFacts(state="open")


def _activity(runtime_view: SessionRuntimeView | None) -> SessionActivityFacts:
    if runtime_view is None:
        return SessionActivityFacts(state="unknown")
    raw_kind = _clean(runtime_view.presence_state) or _clean(runtime_view.runtime_phase)
    state = _ACTIVITY_MAP.get(raw_kind or "", "unknown") if runtime_view.confidence == "live" else "unknown"
    source = _clean(runtime_view.runtime_source)
    if source in {"fallback", "progress"}:
        state = "unknown"
    return SessionActivityFacts(
        state=state,
        raw_kind=raw_kind,
        # Raw provider tool name, like the live projector; `_primary` words it.
        tool=_clean(runtime_view.active_tool or runtime_view.presence_tool),
        source=source,
        observed_at=normalize_utc(runtime_view.presence_updated_at or runtime_view.phase_started_at),
        valid_until=normalize_utc(runtime_view.freshness_expires_at),
    )


# Turn phases a managed Helm session leaves only through an event Longhouse
# observes (the next hook, tool result, or Stop).
_HELM_LEASE_HELD_KINDS = working_raw_phases()
# Transcript lines are stamped by the provider and the phase by the engine, so a
# line newer than the phase by less than this is the same moment, not progress.
_PHASE_SUPERSEDED_SKEW = timedelta(seconds=30)


def _phase_superseded(activity: SessionActivityFacts, transcript_last_at: datetime | None) -> bool:
    """A transcript that advanced past the moment the phase was observed."""
    return (
        activity.observed_at is not None
        and transcript_last_at is not None
        and transcript_last_at > activity.observed_at + _PHASE_SUPERSEDED_SKEW
    )


def helm_activity_held_by_lease(
    activity: SessionActivityFacts,
    *,
    mode: SessionMode,
    control: SessionControlFacts,
    now: datetime,
    transcript_last_at: datetime | None = None,
) -> SessionActivityFacts:
    """Keep a Helm turn's phase live while its control lease is.

    Phase windows are short (thinking 90 s, running 600 s) because they are
    the only evidence an unmanaged session has. A managed Helm session's hooks
    report every way out of thinking/running, and its lease is renewed only
    while the owning process is alive, so a long tool call or a long model
    response is still exactly what was last observed. Its horizon becomes the
    lease's; losing the lease still decays it to "Last observed ...".

    The hold trusts that the way out of the phase was reported. A transcript
    that has advanced past the moment the phase was observed is direct evidence
    it was not: the agent moved on and the exit signal was lost (2026-11-12, an
    OMP session read "Thinking for 2 hours" with its terminal idle). Such a
    phase is superseded, so the hold does not apply and it reads unknown.
    """
    if _phase_superseded(activity, transcript_last_at):
        return activity
    if (
        mode != "helm"
        or activity.state != "unknown"
        or activity.raw_kind not in _HELM_LEASE_HELD_KINDS
        or activity.source in {"fallback", "progress"}
        or control.connection not in {"connected", "degraded"}
        or control.valid_until is None
        or control.valid_until <= now
    ):
        return activity
    return activity.model_copy(update={"state": _ACTIVITY_MAP[activity.raw_kind], "valid_until": control.valid_until})


def _launch(
    *,
    launch_state: str | None,
    error_code: str | None,
    error_message: str | None,
) -> SessionLaunchFacts | None:
    state_map = {
        "launching": "pending",
        "launching_unknown": "dispatched",
        "live": "adopted",
        "launch_failed": "failed",
        "launch_orphaned": "abandoned",
        "pending": "pending",
        "dispatched": "dispatched",
        "adopted": "adopted",
        "failed": "failed",
        "abandoned": "abandoned",
    }
    normalized = state_map.get(_clean(launch_state) or "")
    if normalized is None:
        return None
    return SessionLaunchFacts(
        state=normalized,
        error_code=_clean(error_code),
        error_message=_clean(error_message),
    )


def _run(
    *,
    session: Any,
    runtime_view: SessionRuntimeView | None,
    capabilities: KernelSessionCapabilities,
    liveness: SessionLivenessFacts | None,
    activity: SessionActivityFacts,
    launch: SessionLaunchFacts | None,
    mode: SessionMode,
) -> SessionRunFacts | None:
    if launch is not None and launch.state in {"pending", "dispatched"} and capabilities.run_id is None:
        return SessionRunFacts(lifecycle="starting", started_at=normalize_utc(getattr(session, "started_at", None)))

    terminal = _clean(runtime_view.terminal_state if runtime_view is not None else None)
    terminal_reason = _clean(runtime_view.terminal_reason if runtime_view is not None else None)
    started_at = normalize_utc(capabilities.run_started_at) or normalize_utc(getattr(session, "started_at", None))
    ended_at = normalize_utc(capabilities.run_ended_at)
    run_id = _clean(capabilities.run_id)
    if terminal in _ENDED_RUNTIME_STATES or capabilities.staleness_reason == "process_ended":
        return SessionRunFacts(
            id=run_id,
            lifecycle="ended",
            started_at=started_at,
            ended_at=ended_at,
            end_reason=(
                "run_failed"
                if terminal == "run_failed" and terminal_reason not in FAILED_RUN_END_REASONS
                else terminal_reason or terminal or _clean(capabilities.run_end_reason) or "process_ended"
            ),
        )
    if mode == "console" and capabilities.turn_state in {"queued", "starting"}:
        return SessionRunFacts(
            id=run_id,
            lifecycle="starting",
            started_at=started_at,
        )
    if mode == "console" and capabilities.turn_state in {"active", "draining"}:
        return SessionRunFacts(
            id=run_id,
            lifecycle="running",
            started_at=started_at,
        )
    if run_id is None and activity.state == "unknown" and liveness.process.status != "observed":
        return None
    if liveness.process.status == "observed" or activity.state != "unknown":
        lifecycle: RunLifecycle = "running"
    else:
        lifecycle = "unknown"
    return SessionRunFacts(
        id=run_id,
        lifecycle=lifecycle,
        started_at=started_at,
    )


def _action_unavailable_reason(*, ownership: str, connection: ConnectionState, fallback: str | None) -> tuple[ActionState, str]:
    if ownership == "unowned":
        return "unavailable", "observe_only"
    if connection == "unknown":
        return "unknown", "control_freshness_unknown"
    if connection == "degraded":
        return "unavailable", "control_degraded"
    if connection == "disconnected":
        return "unavailable", "control_disconnected"
    return "unavailable", fallback or "not_granted"


def _operation(
    *,
    available: bool,
    ownership: str,
    connection: ConnectionState,
    fallback: str | None,
    allow_disconnected: bool = False,
) -> SessionActionAvailability:
    if available and (connection == "connected" or (allow_disconnected and connection == "disconnected")):
        return SessionActionAvailability(state="available")
    state, reason = _action_unavailable_reason(ownership=ownership, connection=connection, fallback=fallback)
    return SessionActionAvailability(state=state, reason=reason)


def _control(
    *,
    capabilities: KernelSessionCapabilities,
    liveness: SessionLivenessFacts,
    now: datetime,
) -> SessionControlFacts:
    ownership = (
        "owned" if capabilities.control_owned or capabilities.live_control_available or capabilities.host_reattach_available else "unowned"
    )
    observed_at = normalize_utc(liveness.control.last_seen_at)
    valid_until = normalize_utc(liveness.control.expires_at)
    expired = valid_until is not None and valid_until <= now
    raw_connection = _clean(liveness.control.state)
    if ownership == "unowned":
        connection: ConnectionState = "not_applicable"
    elif expired:
        connection = "unknown"
    elif capabilities.live_control_available:
        connection = "degraded" if _clean(capabilities.connection_state) == "degraded" else "connected"
    elif capabilities.host_reattach_available:
        connection = "disconnected"
    elif raw_connection in {"online", "attached"}:
        connection = "connected"
    elif raw_connection == "degraded":
        connection = "degraded"
    elif raw_connection in {"offline", "detached", "released", "ended"}:
        connection = "disconnected"
    else:
        connection = "unknown"

    fallback = _clean(capabilities.staleness_reason)
    reattach_available = bool(capabilities.host_reattach_available and not capabilities.live_control_available)
    start_turn_blocked_by = capabilities.start_turn_blocked_by
    if capabilities.can_start_turn and liveness.host.state in {"offline", "stale"}:
        start_turn_blocked_by = "machine_offline"
    actions = SessionControlActions(
        start_turn=(
            SessionActionAvailability(state="available")
            if capabilities.can_start_turn and start_turn_blocked_by is None
            else SessionActionAvailability(
                state="unavailable",
                reason=start_turn_blocked_by or "not_console",
            )
        ),
        send_input=_operation(
            available=bool(capabilities.can_send_input and capabilities.live_control_available),
            ownership=ownership,
            connection=connection,
            fallback=fallback,
        ),
        interrupt=_operation(
            available=bool(capabilities.can_interrupt and capabilities.live_control_available),
            ownership=ownership,
            connection=connection,
            fallback=fallback,
        ),
        terminate=_operation(
            available=bool(capabilities.can_terminate and capabilities.live_control_available),
            ownership=ownership,
            connection=connection,
            fallback=fallback,
        ),
        reattach=_operation(
            available=reattach_available,
            ownership=ownership,
            connection=connection,
            fallback="already_connected" if capabilities.live_control_available else fallback,
            allow_disconnected=True,
        ),
        resume=_operation(
            available=bool(capabilities.can_resume and (capabilities.live_control_available or reattach_available)),
            ownership=ownership,
            connection=connection,
            fallback=fallback,
            allow_disconnected=True,
        ),
    )
    return SessionControlFacts(
        ownership=ownership,
        connection=connection,
        connection_id=capabilities.adapter_connection_id or capabilities.connection_id,
        lease_generation=capabilities.lease_generation,
        control_plane=_clean(capabilities.control_plane),
        observed_at=observed_at,
        valid_until=valid_until,
        actions=actions,
    )


def _console_control(capabilities: KernelSessionCapabilities) -> SessionControlFacts:
    """Project Console reachability independently from per-turn actions."""

    projection = capabilities.console_control or project_console_control(
        closed=capabilities.start_turn_blocked_by == "session_closed",
        execution_target_available=capabilities.start_turn_blocked_by != "execution_target_missing",
        turn_state=capabilities.turn_state,
        machine_online=capabilities.start_turn_blocked_by != "machine_offline",
        adapter_available=capabilities.start_turn_blocked_by != "adapter_unavailable",
        interrupt_adapter_available=capabilities.can_interrupt,
    )
    blocked_by = projection.start_turn_blocked_by
    start_turn = (
        SessionActionAvailability(state="available")
        if projection.can_start_turn and blocked_by is None
        else SessionActionAvailability(state="unavailable", reason=blocked_by or "start_turn_unavailable")
    )
    interrupt = (
        SessionActionAvailability(state="available")
        if projection.can_interrupt_active_turn
        else SessionActionAvailability(
            state="unavailable",
            reason=projection.interrupt_unavailable_reason,
        )
    )
    return SessionControlFacts(
        ownership="owned",
        connection=projection.connection,
        actions=SessionControlActions(
            start_turn=start_turn,
            send_input=SessionActionAvailability(state="unavailable", reason="use_start_turn"),
            interrupt=interrupt,
            terminate=SessionActionAvailability(state="unavailable", reason="unsupported"),
            reattach=SessionActionAvailability(state="unavailable", reason="not_helm"),
            resume=SessionActionAvailability(state="unavailable", reason="not_helm"),
        ),
    )


def _interaction(pause_request: dict[str, Any] | None) -> SessionPendingInteractionFacts | None:
    if not isinstance(pause_request, dict) or _clean(pause_request.get("status")) != "pending":
        return None
    raw_kind = _clean(pause_request.get("kind"))
    kind_map = {
        "structured_question": "question",
        "permission_prompt": "permission",
        "plan_approval": "approval",
    }
    kind = kind_map.get(raw_kind or "")
    if kind is None:
        return None
    interaction_id = _clean(pause_request.get("id") or pause_request.get("request_key") or pause_request.get("provider_request_id"))
    if interaction_id is None:
        return None
    return SessionPendingInteractionFacts(
        id=interaction_id,
        kind=kind,
        opened_at=normalize_utc(pause_request.get("occurred_at") or pause_request.get("created_at")),
        resolved_at=normalize_utc(pause_request.get("resolved_at")),
        provider_request_id=_clean(pause_request.get("provider_request_id")),
        can_respond=bool(pause_request.get("can_respond")),
    )


def project_pending_interaction_facts(
    pause_request: dict[str, Any] | None,
) -> SessionPendingInteractionFacts | None:
    """Project one durable interaction axis without presentation policy."""

    return _interaction(pause_request)


def build_archive_session_state_facts(
    *,
    session: Any,
    capabilities: KernelSessionCapabilities,
    launch_state: str | None = None,
    launch_error_code: str | None = None,
    launch_error_message: str | None = None,
    execution_lifetime: str | None = None,
    last_activity_at: datetime | None = None,
    has_visible_transcript_preview: bool = False,
    has_pending_response_turn: bool = False,
    user_messages: int = 0,
    assistant_messages: int = 0,
    archive_state: str | None = None,
    pause_request: dict[str, Any] | None = None,
) -> SessionStateFacts:
    """Project cold/archive rows without inventing ephemeral runtime truth."""

    unavailable = SessionActionAvailability(state="unavailable", reason="search_only")
    control = SessionControlFacts(
        ownership="unowned",
        connection="not_applicable",
        actions=SessionControlActions(
            start_turn=SessionActionAvailability(state="unavailable", reason="not_console"),
            send_input=unavailable,
            interrupt=unavailable,
            terminate=unavailable,
            reattach=unavailable,
            resume=unavailable,
        ),
    )
    return assemble_session_state_facts(
        mode=_mode(session=session, execution_lifetime=execution_lifetime, capabilities=capabilities),
        disposition=_disposition(session=session, runtime_view=None),
        launch=_launch(
            launch_state=launch_state,
            error_code=launch_error_code,
            error_message=launch_error_message,
        ),
        run=None,
        activity=SessionActivityFacts(state="unknown"),
        # A cold archive row has no live delegation evidence; `unknown` is the
        # honest value and must not be read as "nothing is running".
        delegation=SessionDelegationFacts(),
        control=control,
        pending_interaction=project_pending_interaction_facts(pause_request),
        transcript=_transcript(
            session=session,
            last_activity_at=last_activity_at,
            has_visible_transcript_preview=has_visible_transcript_preview,
            has_pending_response_turn=has_pending_response_turn,
            user_messages=user_messages,
            assistant_messages=assistant_messages,
            archive_state=archive_state,
            live_observation=False,
        ),
        host=SessionHostFacts(state="unknown"),
        last_console_result_at=getattr(session, "last_console_result_at", None),
        last_console_result_outcome=getattr(session, "last_console_result_outcome", None),
        last_read_at=getattr(session, "last_read_at", None),
        done_at=getattr(session, "done_at", None),
        last_user_input_at=getattr(session, "last_user_input_at", None),
    )


def assemble_session_state_facts(
    *,
    mode: SessionMode,
    disposition: SessionDispositionFacts,
    launch: SessionLaunchFacts | None,
    run: SessionRunFacts | None,
    activity: SessionActivityFacts,
    delegation: SessionDelegationFacts,
    control: SessionControlFacts,
    pending_interaction: SessionPendingInteractionFacts | None,
    transcript: SessionTranscriptFacts,
    host: SessionHostFacts,
    commit_seq: int | None = None,
    last_console_result_at: datetime | None = None,
    last_console_result_outcome: str | None = None,
    last_read_at: datetime | None = None,
    done_at: datetime | None = None,
    last_user_input_at: datetime | None = None,
    turn: SessionTurnFacts | None = None,
    provider_failure: ProviderFailureFacts | None = None,
) -> SessionStateFacts:
    """Assemble orthogonal axes and apply the single presentation policy."""

    turn = turn or SessionTurnFacts()
    primary = _primary(
        mode=mode,
        disposition=disposition,
        launch=launch,
        run=run,
        activity=activity,
        delegation=delegation,
        control=control,
        interaction=pending_interaction,
        transcript=transcript,
        turn=turn,
        provider_failure=provider_failure,
    )
    access = _access(mode=mode, disposition=disposition, run=run, control=control, transcript=transcript)
    transcript_label = (
        SessionPresentationLabel(
            key="transcript_lagging",
            label="Transcript catching up",
            tone="inactive",
            observed_at=transcript.last_append_at,
        )
        if transcript.convergence == "lagging"
        else None
    )
    normalized_result_at = normalize_utc(last_console_result_at)
    normalized_done_at = normalize_utc(done_at)
    working_set = _working_set(
        mode=mode,
        run=run,
        disposition=disposition,
        activity=activity,
        delegation=delegation,
        control=control,
        interaction=pending_interaction,
        last_console_result_at=normalized_result_at,
        done_at=normalized_done_at,
    )
    return SessionStateFacts(
        mode=mode,
        disposition=disposition,
        launch=launch,
        run=run,
        activity=activity,
        delegation=served_delegation(delegation),
        turn=turn,
        control=control,
        pending_interaction=pending_interaction,
        transcript=transcript,
        host=host,
        working_set=working_set,
        unread=_unread(
            working_set=working_set,
            last_console_result_at=normalized_result_at,
            last_read_at=last_read_at,
            done_at=normalized_done_at,
        ),
        last_result_at=normalized_result_at,
        last_result_outcome=_clean(last_console_result_outcome),
        done_at=normalized_done_at,
        last_user_input_at=normalize_utc(last_user_input_at),
        presentation=SessionPresentation(
            primary=primary,
            signal=_signal(primary=primary, activity=activity, delegation=delegation),
            access=access,
            transcript=transcript_label,
        ),
        commit_seq=commit_seq,
    )


def _unread(
    *,
    working_set: WorkingSet = "open",
    last_console_result_at: datetime | None,
    last_read_at: datetime | None,
    done_at: datetime | None = None,
) -> bool:
    """Has a human seen this open session's latest Console result?

    Derived, never stored: the settle path stamps ``last_console_result_at``
    on terminal Console turns and the preferences endpoint writes
    ``last_read_at`` / ``done_at``. Unread is strictly a sub-state of ``open``:
    a session moved to History (``done_at >= last_console_result_at``) is never
    unread, and Shadow/Helm sessions have no Console result so they are never
    unread.
    """

    if working_set != "open":
        return False
    result_at = normalize_utc(last_console_result_at)
    if result_at is None:
        return False
    normalized_done = normalize_utc(done_at)
    if normalized_done is not None and result_at <= normalized_done:
        return False
    read_at = normalize_utc(last_read_at)
    return read_at is None or result_at > read_at


def _console_evidence_expired(activity: SessionActivityFacts) -> bool:
    """Did this Console run's activity evidence expire rather than never arrive?

    A Console run's lifecycle comes from a durable turn row, so it reads
    `running` until something settles it. That row is not evidence the agent is
    still moving: a machine that loses its network at end-of-run can drop the
    terminal signal, and the turn then claims to be running forever.

    The activity axis is the axis that expires, so it is the one that can tell
    those apart. Evidence that arrived and aged out means the run has gone
    quiet; no evidence at all means the turn was only just dispatched, which is
    the one case where the lifecycle is all we have.
    """

    return activity.state == "unknown" and activity.raw_kind is not None


def _working_set(
    *,
    disposition: SessionDispositionFacts,
    activity: SessionActivityFacts,
    control: SessionControlFacts,
    interaction: SessionPendingInteractionFacts | None,
    delegation: SessionDelegationFacts | None = None,
    mode: SessionMode = "unknown",
    run: SessionRunFacts | None = None,
    last_console_result_at: datetime | None = None,
    done_at: datetime | None = None,
) -> WorkingSet:
    """Is this session part of what the user is currently carrying (Open vs History)?

    For Helm and Shadow, the terminal process is the tab: attached terminal,
    active work, pending interaction, or pending delegation keeps it in Open;
    exiting moves it to History.

    For Console, there is no terminal tab, so Longhouse holds explicit desk
    membership via ``done_at``:
    1. Closed disposition -> History.
    2. Console turn starting/running (with fresh evidence), answerable
       interaction, or live thinking/executing -> Open.
    3. Console with ``done_at`` covering the latest result (``last_console_result_at
       is None or last_console_result_at <= done_at``) -> History (even if
       background delegation still lingers).
    4. Any other Console session -> Open (stays in place until the owner marks
       it Done, or re-opens automatically when a newer turn/result lands).
    """

    if disposition.state == "closed":
        return "history"
    # A Helm or Shadow run ends when its process exits, and nothing it
    # observed before then (a terminal, a hook phase, a question) survives
    # it. Console runs are per turn, so the session outlives them.
    if mode != "console" and run is not None and run.lifecycle == "ended":
        return "history"
    if mode == "console" and run is not None and run.lifecycle in {"starting", "running"} and not _console_evidence_expired(activity):
        return "open"
    if interaction is not None:
        return "open"
    if activity.state in {"thinking", "executing"}:
        return "open"
    if mode == "console":
        normalized_done = normalize_utc(done_at)
        normalized_result = normalize_utc(last_console_result_at)
        if normalized_done is not None and (normalized_result is None or normalized_result <= normalized_done):
            # Work the agent reported after it was put away (a job it started
            # woke it) brings it back for as long as that was the last thing
            # seen: a report that expires between events must not drop it to
            # History and back each time.
            observed = normalize_utc(activity.observed_at)
            if activity.raw_kind in _WORKING_RAW_KINDS and observed is not None and observed > normalized_done:
                return "open"
            return "history"
        return "open"
    # Delegated work keeps an idle Helm/Shadow session in Open while workers
    # it started are still running.
    if delegation is not None and delegation.state == "pending" and delegation.count > 0:
        return "open"
    if control.terminal_attached is True:
        return "open"
    return "history"


_OWNING_AGENT_KINDS = frozenset({"subagent", "agent", "teammate"})


def _agent_key(value: str | None) -> str | None:
    text = (value or "").strip()
    if not text:
        return None
    return text.removeprefix("agent-")


def _fold_delegation(delegation: SessionDelegationFacts) -> tuple[dict[str, int], str]:
    """The background work by kind with each piece counted once, and a note on whose it is.

    A command or monitor an agent started belongs to that agent: while the
    agent works it is part of the agent's work and is not counted again. Once
    the agent has finished (waiting on it, or done, even if it has already
    left the list for `recent_items`), what it left running counts instead of
    it ("2 commands", "1 left by a finished agent"); a nested agent still at
    work counts the same way. An agent that waits on work nobody can name
    still counts, as waiting on its own work.
    """
    if delegation.items is None:
        return dict(delegation.kinds), ""
    visible = [item for item in delegation.items if not item.internal]
    agents: dict[str, SessionDelegationTaskResponse] = {}
    for item in visible:
        key = _agent_key(item.id)
        if key is not None and item.kind in _OWNING_AGENT_KINDS:
            agents.setdefault(key, item)
    finished = {key for key, item in agents.items() if item.status.strip().lower() in _FINISHED_AGENT_STATUSES}
    gone = {
        key
        for item in delegation.recent_items or []
        if item.kind in _OWNING_AGENT_KINDS and (key := _agent_key(item.id)) is not None and key not in agents
    }
    # Who owns each item, when that owner is an agent other than itself.
    owner_of: dict[int, str] = {}
    for item in visible:
        owner = _agent_key(item.parent_agent_id)
        if owner is not None and (owner in agents or owner in gone) and owner != _agent_key(item.id):
            owner_of[id(item)] = owner
    left_behind = 0
    owners_with_leftovers: set[str | None] = set()
    for item in visible:
        owner = owner_of.get(id(item))
        if owner is not None and (owner in finished or owner in gone):
            left_behind += 1
            owners_with_leftovers.add(owner)
    kinds: dict[str, int] = {}
    waiting_on_unnamed = 0
    for item in visible:
        owner = owner_of.get(id(item))
        if item.kind in _OWNING_AGENT_KINDS:
            key = _agent_key(item.id)
            if key is not None and agents.get(key) is not item:
                continue
            if key in owners_with_leftovers:
                continue
            if item.status.strip().lower() in PASSIVE_DELEGATION_STATUSES:
                waiting_on_unnamed += 1
        elif owner is not None and owner not in owners_with_leftovers:
            # Part of a working agent's work.
            continue
        kinds[item.kind] = kinds.get(item.kind, 0) + 1
    notes = []
    if left_behind:
        notes.append(f"{left_behind} left by {'a finished agent' if len(owners_with_leftovers) == 1 else 'finished agents'}")
    if waiting_on_unnamed:
        notes.append(f"{waiting_on_unnamed} waiting on {'its' if waiting_on_unnamed == 1 else 'their'} own work")
    return kinds, f" ({'; '.join(notes)})" if notes else ""


def _delegation_phrase(delegation: SessionDelegationFacts) -> tuple[str, str]:
    """The background work as counted nouns, and a note on whose it is (`_fold_delegation`)."""
    kinds, note = _fold_delegation(delegation)
    parts = counted_kinds(kinds)
    count = sum(kinds.values()) if delegation.items is not None else delegation.count
    return (" · ".join(parts) if parts else f"{count} background {'task' if count == 1 else 'tasks'}"), note


def _delegation_label(delegation: SessionDelegationFacts, *, blocked: bool = False) -> str:
    """Background work in counted nouns.

    A loop blocked on its workers is waiting on them ("Waiting on 3
    agents"). Otherwise the turn is over and the work merely outlives it,
    so it is still running ("1 command still running"), never a wait that
    makes a finished turn read as busy.
    """
    counted, note = _delegation_phrase(delegation)
    if not blocked and delegation.kinds.get("shell") == delegation.count and delegation.count > 0 and not note:
        return f"{delegation.count} background {'command' if delegation.count == 1 else 'commands'}"
    return f"Waiting on {counted}{note}" if blocked else f"{counted} still running{note}"


def delegation_summary(delegation: SessionDelegationFacts) -> str | None:
    """The background line every client shows ("2 commands running (1 left by a finished agent)").

    Counted by the same rule as the session's label, so the line and the label
    never disagree on how much is running. A report past its window says what
    was last seen ("Last observed: 2 commands running"), never that it runs.
    None when nothing is reported.
    """
    if delegation.count <= 0 or delegation.state == "none":
        return None
    counted, note = _delegation_phrase(delegation)
    line = f"{counted} running{note}"
    return f"Last observed: {line}" if delegation.state == "unknown" else line


def served_delegation(delegation: SessionDelegationFacts) -> SessionDelegationFacts:
    """The delegation as served: each piece of work counted once in `count` and
    `kinds` (`_fold_delegation`), with the line that says it."""
    update: dict[str, Any] = {"summary": delegation_summary(delegation)}
    if delegation.items is not None and delegation.count > 0:
        kinds, _ = _fold_delegation(delegation)
        update["kinds"] = kinds
        update["count"] = sum(kinds.values())
    return delegation.model_copy(update=update)


def _delegation_counted(delegation: SessionDelegationFacts) -> str:
    """The background work as counted nouns, for a label whose main loop is working."""
    counted, note = _delegation_phrase(delegation)
    return f"{counted}{note}"


def _with_background(label: str, delegation: SessionDelegationFacts) -> str:
    """A working main loop's label, with any background work beside it.

    The headline is the main loop's own state; background work that runs at the
    same time is part of what the session is doing, so it rides along
    ("Running a command · 3 subagents") instead of competing for the headline.
    """

    if delegation.state != "pending" or delegation.count <= 0:
        return label
    return f"{label} · {_delegation_counted(delegation)}"


def _main_label(label: str, delegation: SessionDelegationFacts) -> str | None:
    """`label` when `_with_background` would add to it, else None (the label already is the main loop's)."""

    return label if _with_background(label, delegation) != label else None


_ACTIVE_AGENT_KINDS = frozenset({"subagent", "teammate"})
TERMINAL_DELEGATION_STATUSES = frozenset(
    {"completed", "failed", "killed", "stopped", "cancelled", "canceled", "aborted", "timed_out", "expired", "done", "error"}
)
PASSIVE_DELEGATION_STATUSES = frozenset({"waiting", "idle", "paused"})
_PASSIVE_OR_TERMINAL_DELEGATION_STATUSES = PASSIVE_DELEGATION_STATUSES | TERMINAL_DELEGATION_STATUSES
_FINISHED_AGENT_STATUSES = _PASSIVE_OR_TERMINAL_DELEGATION_STATUSES


def _delegation_has_active_agent(delegation: SessionDelegationFacts) -> bool:
    """Whether any delegated task is an actively working subagent/teammate rather than a passive wait."""
    if delegation.items is not None:
        return any(
            not item.internal
            and item.kind in _ACTIVE_AGENT_KINDS
            and item.status.strip().lower() not in _PASSIVE_OR_TERMINAL_DELEGATION_STATUSES
            for item in delegation.items
        )
    return any(delegation.kinds.get(kind, 0) > 0 for kind in _ACTIVE_AGENT_KINDS)


def helm_idle_persists(
    *,
    mode: SessionMode,
    run: SessionRunFacts | None,
    activity: SessionActivityFacts,
    control: SessionControlFacts | None,
) -> bool:
    """Whether an expired idle/needs_user observation still stands for a Helm run.

    A managed Helm session reports every turn start through its hooks or channel,
    so while its control lease or terminal attachment is live, an idle observation
    whose own short lease lapsed has not been contradicted: Longhouse would have
    seen a new turn begin. The headline ("Idle") and the input gate (turn start, the
    queue drain) both ask this one question; answering it twice is how a session
    headlined Idle parked a message for a turn boundary that was never coming.
    """

    return (
        run is not None
        and mode == "helm"
        and control is not None
        and activity.state == "unknown"
        and activity.raw_kind in _HELM_PERSISTENT_IDLE_KINDS
        and (control.connection in {"connected", "degraded"} or control.terminal_attached is True)
    )


# The activity states the queue drain dispatches into: a turn boundary.
# Anything else, including a session the catalog cannot project at all, is not
# one, and a turn start parks rather than dispatching into a turn whose state is unknown.
# Whether a *present* activity observation is still fresh is the head reducer's
# decision, and this gate inherits it rather than second-guessing it.
TURN_START_DISPATCHABLE_ACTIVITY_STATES = frozenset({"quiescent", "blocked"})
# A turn a steer can enter. The composer's steer capability, the router's
# delivery gate and `send_affordance`'s "this target is executing" all read this
# one set, so the phone cannot offer a steer the server would refuse (or, the
# 2026-10-01 case, queue a message the placeholder said it was steering).
STEERABLE_ACTIVITY_STATES = frozenset({"thinking", "executing"})


def input_activity_state(facts: SessionStateFacts) -> str:
    """The activity state a turn start and the queue drain gate on.

    It is the served activity state, except that an idle Helm session whose idle
    observation expired reads as ``quiescent`` exactly where the headline reads
    "Idle" (``helm_idle_persists``). Anything else stays what the head reducer
    decided, including ``unknown``: a running phase that went stale is not a turn
    boundary, and a session with no activity evidence at all is not one either.
    """

    if helm_idle_persists(mode=facts.mode, run=facts.run, activity=facts.activity, control=facts.control):
        return "quiescent"
    return facts.activity.state


def _provider_failure_label(failure_class: str, observed_at: datetime | None) -> SessionPresentationLabel:
    if failure_class == "auth":
        return SessionPresentationLabel(
            key="provider_auth_required",
            label=failure_headline(failure_class),
            tone="blocked",
            observed_at=observed_at,
        )
    if failure_class == "model":
        # Its own key, so a client offers another model only when the provider
        # said the model was the problem, never as a guess at any failure.
        return SessionPresentationLabel(
            key="provider_model_unavailable",
            label=failure_headline(failure_class),
            tone="blocked",
            observed_at=observed_at,
        )
    return SessionPresentationLabel(key="provider_error", label=failure_headline(failure_class), tone="blocked", observed_at=observed_at)


def _primary(
    *,
    mode: SessionMode,
    disposition: SessionDispositionFacts,
    launch: SessionLaunchFacts | None,
    run: SessionRunFacts | None,
    activity: SessionActivityFacts,
    delegation: SessionDelegationFacts,
    control: SessionControlFacts,
    interaction: SessionPendingInteractionFacts | None,
    transcript: SessionTranscriptFacts,
    turn: SessionTurnFacts | None = None,
    provider_failure: ProviderFailureFacts | None = None,
) -> SessionPresentationLabel | None:
    if disposition.state == "closed":
        return SessionPresentationLabel(key="closed", label="Closed", tone="closed", observed_at=disposition.closed_at)
    if launch is not None and launch.state in {"failed", "abandoned"}:
        return SessionPresentationLabel(key="launch_failed", label="Launch failed", tone="blocked")
    if run is not None and run.lifecycle == "starting":
        return SessionPresentationLabel(key="starting", label="Starting", tone="active", observed_at=run.started_at)
    if interaction is not None and interaction.can_respond:
        if interaction.kind == "question":
            return SessionPresentationLabel(
                key="needs_answer",
                label="Needs your answer",
                tone="blocked",
                observed_at=interaction.opened_at,
            )
        return SessionPresentationLabel(
            key="needs_approval",
            label="Needs approval",
            tone="blocked",
            observed_at=interaction.opened_at,
        )
    # The provider said it started compacting its context (Claude's PreCompact,
    # an OMP or Pi compaction event, ...): a minute or two with no output that
    # would otherwise read as a hung "Thinking". It ends with the provider's
    # own next phase, or once transcript rows land after it: the compaction's
    # own row, or the turn moving on without the end signal reaching us.
    if activity.state == "thinking" and activity.raw_kind == "compacting" and not _phase_superseded(activity, transcript.last_append_at):
        return SessionPresentationLabel(
            key="compacting",
            label=_with_background("Compacting context", delegation),
            tone="thinking",
            observed_at=activity.observed_at,
            main_label=_main_label("Compacting context", delegation),
        )
    # An open turn whose model has gone quiet because it is waiting on its
    # workers is not thinking. Only a producer that says its loop is blocked
    # may claim this, and never over a tool call that is running.
    if (
        activity.state == "thinking"
        and delegation.state == "pending"
        and delegation.count > 0
        and delegation.blocks_parent
        and not (turn is not None and turn.active_call_count)
    ):
        return SessionPresentationLabel(
            key="delegated_work",
            label=_delegation_label(delegation, blocked=True),
            tone="active",
            observed_at=delegation.observed_at,
        )
    # A turn whose model requests keep failing is not thinking: the provider is
    # waiting to retry (Antigravity retries an exhausted quota nine times) or
    # has given up without closing the turn. The transcript says so; a generic
    # "turn running" claim does not outrank it. (A failure from before the
    # newest message is not projected at all.)
    if activity.state == "thinking" and provider_failure is not None:
        return _provider_failure_label(provider_failure.failure_class, provider_failure.observed_at)
    if activity.state == "thinking":
        # ACP keeps an open prompt alive even while silent. Transcript tasks
        # alone establish neither a blocked parent nor active inference.
        label = "Turn open" if activity.source == "antigravity_acp" and delegation.source == "transcript" else "Thinking"
        return SessionPresentationLabel(
            key="thinking",
            label=_with_background(label, delegation),
            tone="thinking",
            observed_at=activity.observed_at,
            main_label=_main_label(label, delegation),
        )
    if activity.state == "executing":
        # Several calls at once read as a count, so web and iOS say the same
        # thing; otherwise the canonical present-tense phrase from
        # config/tool-tiers.json ("Running a command"), never the raw provider
        # name; no named tool reads "Working".
        calls = turn.active_call_count if turn is not None else None
        label = f"{calls} calls running" if calls is not None and calls > 1 else (tool_status_phrase(activity.tool) or "Working")
        return SessionPresentationLabel(
            key="executing",
            label=_with_background(label, delegation),
            tone="running",
            observed_at=activity.observed_at,
            main_label=_main_label(label, delegation),
        )
    if activity.state == "stalled":
        return SessionPresentationLabel(key="stalled", label="Stalled", tone="stalled", observed_at=activity.observed_at)
    # There is deliberately no `blocked` rung. A block is a provider statement
    # about itself; presenting it as the session's headline asserted that *the
    # user* owed something, on an observation carrying no key. Only the
    # interaction axis above may claim a wait. A raw block still reaches the
    # reader through `_LAST_SEEN_LABEL` once its evidence is past.
    # Delegated work outlives the parent's own activity, so it is the one thing
    # that may speak for a session whose loop is not doing anything. It never
    # outranks a question or the main loop actually working: those are both
    # decided above, and a block no longer competes for this rung.
    if delegation.state == "pending" and delegation.count > 0 and activity.state in {"quiescent", "unknown"}:
        return SessionPresentationLabel(
            key="delegated_work",
            label=_delegation_label(delegation),
            tone="active" if _delegation_has_active_agent(delegation) else "idle",
            observed_at=delegation.observed_at,
        )

    # A provider-side failure (authentication, credits, rate limit, model,
    # outage, network, crash) is primary only when no answerable interaction or
    # fresh activity/delegation claim describes work the user can still
    # continue. A run that ended on one says which; a provider that stays open
    # after one (Helm, Shadow) says so in its transcript.
    failure_class = failure_class_of_code(run.end_reason) if run is not None and run.lifecycle == "ended" else None
    failure_at = run.ended_at if failure_class is not None and run is not None else None
    if failure_class is None and provider_failure is not None:
        failure_class, failure_at = provider_failure.failure_class, provider_failure.observed_at
    if failure_class is not None:
        return _provider_failure_label(failure_class, failure_at)
    # A terminal failure is a durable outcome, not an answerable interaction.
    # Fresh work, authentication, or an answerable interaction above retains
    # primary precedence.
    if run is not None and run.lifecycle == "ended" and run.end_reason in FAILED_RUN_END_REASONS:
        return SessionPresentationLabel(
            key="ended",
            label="Run failed",
            tone="blocked",
            observed_at=run.ended_at,
        )
    # Background work whose last report is past its window is not claimed as
    # running: it is what was last seen, and clients add its age, as for a main
    # loop whose evidence went stale.
    # A main-loop observation newer than the report outranks it: a fresh
    # Idle is what the session is doing now.
    if (
        delegation.state == "unknown"
        and delegation.count > 0
        and (
            activity.state == "unknown"
            or (
                activity.state == "quiescent"
                and activity.observed_at is not None
                and delegation.observed_at is not None
                and activity.observed_at <= delegation.observed_at
            )
        )
        # A Console run ends with every turn; its background work outlives it.
        and (run is None or run.lifecycle != "ended" or mode == "console")
    ):
        return SessionPresentationLabel(
            key="no_recent_activity",
            label=delegation_summary(delegation) or "Last observed: background work",
            tone="quiet",
            observed_at=delegation.observed_at,
        )
    if activity.state == "quiescent":
        return SessionPresentationLabel(key="idle", label="Idle", tone="idle", observed_at=activity.observed_at)
    # Work the session reported after its run ended (an agent woken by its own
    # background job opens no run) does not turn into "Idle" when that report
    # expires: the last thing seen was work, so that is what the label says.
    if (
        run is not None
        and run.lifecycle == "ended"
        and activity.state == "unknown"
        and activity.raw_kind in _WORKING_RAW_KINDS
        and activity.observed_at is not None
        and (run.ended_at is None or activity.observed_at > run.ended_at)
    ):
        return SessionPresentationLabel(
            key="no_recent_activity",
            label=_LAST_SEEN_LABEL[activity.raw_kind],
            tone="quiet",
            observed_at=activity.observed_at,
        )
    if (mode == "console" or control.actions.start_turn.state == "available") and run is not None and run.lifecycle == "ended":
        return SessionPresentationLabel(key="idle", label="Idle", tone="idle", observed_at=run.ended_at)
    if run is not None and run.lifecycle == "ended":
        return SessionPresentationLabel(
            key="ended",
            label="Ended",
            tone="closed",
            observed_at=run.ended_at,
        )
    if mode == "console" and run is not None and run.lifecycle == "running" and not _console_evidence_expired(activity):
        return SessionPresentationLabel(key="executing", label="Working", tone="running", observed_at=run.started_at)
    if (
        mode == "console"
        and run is None
        and control.ownership == "owned"
        and control.connection == "connected"
        and control.actions.start_turn.state == "available"
    ):
        return SessionPresentationLabel(key="ready", label="Ready", tone="idle")
    # For a managed Helm session, a fresh control lease or attached terminal is
    # itself the evidence that nothing has changed since the last idle/
    # needs_user observation -- Longhouse would have observed a new turn start.
    # Stay a plain "Idle" instead of decaying into a last-seen note purely
    # because the (much shorter) activity freshness window passed; only the
    # liveness evidence itself going stale should demote it further down. This
    # must run before the generic cross-axis block below, which would otherwise
    # read the same expired activity as "Last observed idle".
    if helm_idle_persists(mode=mode, run=run, activity=activity, control=control):
        return SessionPresentationLabel(key="idle", label="Idle", tone="idle", observed_at=activity.observed_at)
    # Cross-axis composition: the activity axis is `unknown` (its evidence
    # expired), but we still hold the expired observation and the control lease
    # is live. Control does not create activity here; it only bounds how long an
    # expired activity observation stays presentable.
    if (
        run is not None
        and activity.state == "unknown"
        and activity.raw_kind is not None
        # Console dispatches through the Machine Agent and holds no lease, so its
        # connection is always `not_applicable`. Requiring a live lease here kept
        # Console out of this label entirely and left it on the unbounded
        # "Working" above.
        and (mode == "console" or control.connection in {"connected", "degraded"})
    ):
        last_seen = _LAST_SEEN_LABEL.get(activity.raw_kind)
        if last_seen is not None:
            return SessionPresentationLabel(
                key="no_recent_activity",
                label=last_seen,
                tone="quiet",
                observed_at=activity.observed_at,
            )
    if run is not None:
        return SessionPresentationLabel(key="activity_unknown", label="Activity unknown", tone="quiet")
    # A Shadow session Longhouse only ever read from a transcript: no run, no live
    # evidence has ever arrived for it (`raw_kind` would name one), and nothing is
    # tailing it now. That is every session a fresh host imports, and "Activity
    # unknown" on each row reads as a fault on a first screen. The label states
    # what Longhouse holds; it claims neither that the session ended nor that it
    # is idle. The tone stays "inactive", what clients already read for a row
    # with no primary label, so nothing keyed on it (data-status, the iOS stale
    # note) changes. A session that is being observed live, or whose live
    # evidence merely expired, is not "imported" and keeps its own wording or none.
    if mode == "shadow" and activity.state == "unknown" and activity.raw_kind is None and not transcript.live_observation:
        return SessionPresentationLabel(key="imported", label="Imported", tone="inactive")
    return None


_ATTENTION_TONES = frozenset({"blocked", "stalled"})
_WORKING_TONES = frozenset({"running", "thinking", "active"})
_QUIET_PRIMARY_KEYS = frozenset({"idle", "ready"})


def _signal(
    *,
    primary: SessionPresentationLabel | None,
    activity: SessionActivityFacts,
    delegation: SessionDelegationFacts,
) -> SessionPresentationSignal:
    """Map the primary label onto the attention axis.

    Attention is what the headline already says the user owes: a question, an
    approval, a stall, a failed launch or run, a provider sign-in. A raw
    provider block without a key is not attention, for the reason `_primary`
    gives for having no `blocked` rung. Anything the headline cannot vouch
    for -- imported history, expired or missing evidence -- is `unknown`, never
    quiet: absence of evidence is not idleness.
    """

    if primary is None:
        return SessionPresentationSignal(state="unknown")
    if primary.key == "closed" or primary.tone == "closed":
        return SessionPresentationSignal(state="closed")
    if primary.tone in _ATTENTION_TONES:
        return SessionPresentationSignal(
            state="attention",
            valid_until=activity.valid_until if primary.key == "stalled" else None,
        )
    if primary.tone in _WORKING_TONES:
        if primary.key == "delegated_work":
            valid_until = delegation.valid_until
        elif activity.state in {"thinking", "executing"}:
            valid_until = activity.valid_until
        else:
            valid_until = None
        return SessionPresentationSignal(state="working", valid_until=valid_until)
    if primary.key == "delegated_work" and primary.tone == "idle":
        return SessionPresentationSignal(state="quiet", valid_until=delegation.valid_until)
    if primary.key in _QUIET_PRIMARY_KEYS:
        return SessionPresentationSignal(state="quiet")
    return SessionPresentationSignal(state="unknown")


def _console_access(control: SessionControlFacts) -> SessionPresentationLabel | None:
    """Console's access question is "can Longhouse dispatch a turn here?".

    Console has no lease to degrade — it dispatches through the Machine Agent.
    Answering with the Helm vocabulary produced "Control degraded" for the
    ordinary case of a finished run on a machine that simply does not advertise
    a turn adapter, which reads as a Longhouse fault and says nothing the user
    can act on. `start_turn.reason` already carries the typed blocker, so name
    that instead, and keep the alarming tone for the one blocker that is a real
    outage (the machine is unreachable).
    """

    start_turn = control.actions.start_turn
    if start_turn.state == "available":
        return SessionPresentationLabel(
            key="live_control",
            label="Live control",
            tone="live",
            observed_at=control.observed_at,
        )
    reason = _clean(start_turn.reason)
    if reason == "session_closed":
        # `_access` already drops the chip for a closed disposition; this covers
        # a blocker that arrives before the disposition catches up.
        return None
    if reason == "machine_offline":
        return SessionPresentationLabel(
            key="machine_offline",
            label="Machine offline",
            tone="degraded",
            observed_at=control.observed_at,
        )
    if reason == "adapter_unavailable":
        return SessionPresentationLabel(
            key="console_no_turn_path",
            label="Can't send",
            tone="inactive",
            observed_at=control.observed_at,
        )
    if reason == "execution_target_missing":
        return SessionPresentationLabel(
            key="console_no_target",
            label="No target",
            tone="inactive",
            observed_at=control.observed_at,
        )
    if reason == "native_thread_missing":
        return SessionPresentationLabel(
            key="console_no_target",
            label="No thread",
            tone="inactive",
            observed_at=control.observed_at,
        )
    return None


def _access(
    *,
    mode: SessionMode,
    disposition: SessionDispositionFacts,
    run: SessionRunFacts | None,
    control: SessionControlFacts,
    transcript: SessionTranscriptFacts,
) -> SessionPresentationLabel | None:
    # A closed session has no access left to describe and the primary label
    # already says Closed. Deciding this here rather than from a start_turn
    # blocker also survives the two ways a session becomes closed: `user_closed`
    # writes `closed_at` and leaves `ended_at` NULL, so a blocker-only guard let
    # "Closed" sit beside "Live control".
    if disposition.state == "closed":
        return None
    # Console does not fall through to the Helm ladder while Longhouse owns the
    # dispatch path: borrowing lease vocabulary there is what produced "Control
    # degraded" on a healthy machine. Unowned rows are a different question —
    # archive and search projections are Console-moded but have no control at
    # all, and the ladder below is what knows how to say "Search only".
    if mode == "shadow" and control.actions.start_turn.state == "available":
        # Starting a Console turn grants no control over the original terminal.
        return None
    if mode == "console" and control.ownership == "owned":
        return _console_access(control)
    # A Helm run that has ended has no access left to describe. Ending the run
    # clears the durable run id, which by design rejects every run-bound control
    # head (`session_state_facts_projector._active_run_id`), so the served
    # control facts fall back to owned/unknown. Reading that ladder rung
    # produced "Control unknown" — a lease diagnostic — on every ended Helm
    # session, rendered as a fault. Access and continuation are separate axes:
    # say nothing here and let the `resume` action carry the next step.
    if mode == "helm" and run is not None and run.lifecycle == "ended":
        return None
    live_actions = (
        control.actions.start_turn,
        control.actions.send_input,
        control.actions.interrupt,
        control.actions.terminate,
    )
    if control.ownership == "owned" and (control.connection == "connected" or any(action.state == "available" for action in live_actions)):
        return SessionPresentationLabel(
            key="live_control",
            label="Live control",
            tone="live",
            observed_at=control.observed_at,
        )
    if control.actions.reattach.state == "available":
        return SessionPresentationLabel(
            key="reattach",
            label="Reattach",
            tone="reattach",
            observed_at=control.observed_at,
        )
    if control.connection == "degraded":
        return SessionPresentationLabel(
            key="control_degraded",
            label="Control degraded",
            tone="degraded",
            observed_at=control.observed_at,
        )
    if control.ownership == "owned" and control.connection == "unknown":
        return SessionPresentationLabel(
            key="control_unknown",
            label="Control unknown",
            tone="inactive",
            observed_at=control.observed_at,
        )
    if control.ownership == "owned" and control.connection == "connected":
        return SessionPresentationLabel(
            key="read_only",
            label="Read only",
            tone="neutral",
            observed_at=control.observed_at,
        )
    if control.ownership == "unowned" and transcript.live_observation:
        return SessionPresentationLabel(
            key="observe_only",
            label="Observe only",
            tone="observe",
            observed_at=transcript.last_append_at,
        )
    if transcript.searchable:
        return SessionPresentationLabel(key="search_only", label="Search only", tone="search")
    return None


def build_session_state_facts(
    *,
    session: Any,
    runtime_view: SessionRuntimeView | None,
    capabilities: KernelSessionCapabilities,
    liveness: SessionLivenessFacts | None,
    pause_request: dict[str, Any] | None = None,
    launch_state: str | None = None,
    launch_error_code: str | None = None,
    launch_error_message: str | None = None,
    execution_lifetime: str | None = None,
    last_activity_at: datetime | None = None,
    has_visible_transcript_preview: bool = False,
    has_pending_response_turn: bool = False,
    user_messages: int = 0,
    assistant_messages: int = 0,
    archive_state: str | None = None,
    now: datetime | None = None,
    delegation: SessionDelegationFacts | None = None,
) -> SessionStateFacts:
    """Project the target contract from legacy evidence without serving legacy copy."""

    current_now = _now(now)
    if liveness is None:
        liveness = build_session_liveness_facts(
            runtime_view=runtime_view,
            capabilities=capabilities,
            last_activity_at=last_activity_at,
            now=current_now,
        )
    disposition = _disposition(session=session, runtime_view=runtime_view)
    activity = _activity(runtime_view)
    launch = _launch(
        launch_state=launch_state,
        error_code=launch_error_code,
        error_message=launch_error_message,
    )
    mode = _mode(
        session=session,
        execution_lifetime=execution_lifetime,
        capabilities=capabilities,
    )
    run = _run(
        session=session,
        runtime_view=runtime_view,
        capabilities=capabilities,
        liveness=liveness,
        activity=activity,
        launch=launch,
        mode=mode,
    )
    control = (
        _console_control(capabilities)
        if mode == "console"
        else _control(
            capabilities=capabilities,
            liveness=liveness,
            now=current_now,
        )
    )
    activity = helm_activity_held_by_lease(activity, mode=mode, control=control, now=current_now, transcript_last_at=last_activity_at)
    interaction = _interaction(pause_request)
    transcript = _transcript(
        session=session,
        last_activity_at=last_activity_at,
        has_visible_transcript_preview=has_visible_transcript_preview,
        has_pending_response_turn=has_pending_response_turn,
        user_messages=user_messages,
        assistant_messages=assistant_messages,
        archive_state=archive_state,
        live_observation=bool(has_visible_transcript_preview or capabilities.observe_only),
    )
    host_state = _clean(liveness.host.state)
    if host_state not in {"online", "stale", "offline"}:
        host_state = "unknown"
    return assemble_session_state_facts(
        mode=mode,
        disposition=disposition,
        launch=launch,
        run=run,
        activity=activity,
        delegation=delegation or SessionDelegationFacts(),
        control=control,
        pending_interaction=interaction,
        transcript=transcript,
        host=SessionHostFacts(
            state=host_state,
            observed_at=normalize_utc(liveness.host.last_seen_at),
        ),
        last_console_result_at=getattr(session, "last_console_result_at", None),
        last_console_result_outcome=getattr(session, "last_console_result_outcome", None),
        last_read_at=getattr(session, "last_read_at", None),
        done_at=getattr(session, "done_at", None),
        last_user_input_at=getattr(session, "last_user_input_at", None),
    )


def infer_context_window(
    provider: str | None,
    model: str | None,
    context_tokens: int | None = None,
) -> int | None:
    """Derive model context window when the provider omits it from step.usage.

    Only infers documented 1M Claude models (Opus 4.6/4.7/5, Sonnet 4.6, explicit
    `[1m]` tags, or observed Claude context > 200k). Returns None otherwise so
    native provider windows or pure `usage_latest` callers remain unchanged.
    """
    raw_model = str(model or "").strip().lower()
    raw_provider = str(provider or "").strip().lower()
    is_claude = (
        raw_provider == "claude"
        or "claude" in raw_model
        or any(token in raw_model for token in ("opus-4-6", "opus-4.6", "opus-4-7", "opus-4.7", "opus-5", "sonnet-4-6", "sonnet-4.6"))
    )
    if not is_claude:
        return None
    if "[1m]" in raw_model or raw_model.endswith("-1m") or raw_model.endswith(":1m"):
        return 1_000_000
    if any(
        token in raw_model
        for token in (
            "opus-4-6",
            "opus-4.6",
            "opus-4-7",
            "opus-4.7",
            "opus-5",
            "sonnet-4-6",
            "sonnet-4.6",
        )
    ):
        return 1_000_000
    if isinstance(context_tokens, int) and context_tokens > 200_000:
        return 1_000_000
    return None


__all__ = [
    "ACCESS_PRESENTATION_KEYS",
    "helm_activity_held_by_lease",
    "PASSIVE_DELEGATION_STATUSES",
    "PRESENTATION_POLICY_VERSION",
    "PRIMARY_PRESENTATION_KEYS",
    "SIGNAL_STATES",
    "STATE_CONTRACT_VERSION",
    "TERMINAL_DELEGATION_STATUSES",
    "TRANSCRIPT_PRESENTATION_KEYS",
    "SessionActionAvailability",
    "SessionActivityFacts",
    "SessionControlFacts",
    "SessionDispositionFacts",
    "SessionLaunchFacts",
    "SessionPendingInteractionFacts",
    "SessionPresentation",
    "SessionPresentationLabel",
    "SessionPresentationSignal",
    "SessionRunFacts",
    "SessionStateFacts",
    "SessionTranscriptFacts",
    "SessionToolCall",
    "SessionTurnFacts",
    "assemble_session_state_facts",
    "build_session_state_facts",
    "infer_context_window",
    "project_pending_interaction_facts",
    "project_transcript_facts",
    "session_state_contract_manifest",
]
