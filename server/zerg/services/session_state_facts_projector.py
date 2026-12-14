"""Session-state projection from one catalog snapshot.

Two projections live here and they are not interchangeable:

- `project_served_session_state_facts` is **served**. `claim_queued_input`
  authorizes against it, so it is on a real control path.
- `project_shadow_session_state_facts` is **diagnostic**, and feeds the
  state-diagnostics endpoint only.

Reducer heads provide expiring machine observations; durable catalog rows in the
same snapshot provide lifecycle facts.

This file previously described itself as non-served and diagnostic in full. That
stopped being true when the served projection was added, and the stale wording
survived long enough to mislead a design review into treating the fact pipeline
as safe to defer.
"""

from __future__ import annotations

import json
from collections.abc import Collection
from collections.abc import Mapping
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any
from typing import Literal

from pydantic import BaseModel
from pydantic import ConfigDict
from pydantic import Field

from zerg.machine_evidence import canonical_evidence_hash
from zerg.services.background_tasks import BackgroundTasks
from zerg.services.background_tasks import is_child_session
from zerg.services.background_tasks import is_timer
from zerg.services.background_tasks import task_kind
from zerg.services.console_control_projection import ConsoleControlProjection
from zerg.services.provider_failure import failure_class_of_code
from zerg.services.session_provider_facts import provider_facts_from_rows
from zerg.services.session_runtime import DELIBERATE_SIGNALS
from zerg.services.session_runtime import FAILED_RUN_END_REASONS
from zerg.services.session_runtime import RUN_END_TERMINAL_STATES
from zerg.services.session_runtime import RUN_TERMINAL_STATES
from zerg.services.session_state_contract import PASSIVE_DELEGATION_STATUSES
from zerg.services.session_state_contract import STATE_CONTRACT_VERSION
from zerg.services.session_state_contract import TERMINAL_DELEGATION_STATUSES
from zerg.services.session_state_contract import ProviderFailureFacts
from zerg.services.session_state_contract import SessionActionAvailability
from zerg.services.session_state_contract import SessionActivityFacts
from zerg.services.session_state_contract import SessionControlActions
from zerg.services.session_state_contract import SessionControlFacts
from zerg.services.session_state_contract import SessionDelegationFacts
from zerg.services.session_state_contract import SessionDelegationProgress
from zerg.services.session_state_contract import SessionDelegationTaskResponse
from zerg.services.session_state_contract import SessionDispositionFacts
from zerg.services.session_state_contract import SessionHostFacts
from zerg.services.session_state_contract import SessionLaunchFacts
from zerg.services.session_state_contract import SessionMode
from zerg.services.session_state_contract import SessionPendingInteractionFacts
from zerg.services.session_state_contract import SessionRunFacts
from zerg.services.session_state_contract import SessionStateFacts
from zerg.services.session_state_contract import SessionToolCall
from zerg.services.session_state_contract import SessionTranscriptFacts
from zerg.services.session_state_contract import SessionTurnFacts
from zerg.services.session_state_contract import assemble_session_state_facts
from zerg.services.session_state_contract import helm_activity_held_by_lease
from zerg.services.tool_presentation import tool_status_phrase
from zerg.storage_v2.turn_state import decode_turn_json
from zerg.storage_v2.turn_state import turn_time

UnsupportedFactFamily = Literal[
    "mode",
    "disposition",
    "launch",
    "run",
    "pending_interaction",
    "transcript",
    "host",
    "presentation",
]

SHADOW_SUPPORTED_FAMILIES: tuple[str, ...] = ("mode", "disposition", "launch", "run", "activity", "delegation", "control")
SHADOW_UNSUPPORTED_FAMILIES: tuple[UnsupportedFactFamily, ...] = (
    "pending_interaction",
    "transcript",
    "host",
    "presentation",
)
_AUTHORITY_RANK = {
    ("activity", "provider_runtime"): 1,
    ("delegation", "provider_runtime"): 1,
    ("control", "provider_control"): 1,
    ("continuation", "retained_launch_contract"): 1,
}
_ACTIVITY_STATE = {
    "thinking": "thinking",
    "running": "executing",
    "idle": "quiescent",
    "needs_user": "quiescent",
    # A block is a provider saying *it* is waiting. It is not a claim that the
    # user owes something: only a keyed interaction licenses that, and it is a
    # separate axis. Mapping the state to `blocked` let an id-less observation
    # become the session's headline — the 2026-09-18 incident, where a Claude
    # session read "Blocked" while its transcript showed the question already
    # answered. The raw kind survives for disclosure; the state does not assert.
    "blocked": "quiescent",
    "stalled": "stalled",
}
_ACTION_OPERATION = {
    "send_input": "send_input",
    "interrupt": "interrupt",
    "terminate": "terminate",
    "resume": "resume",
}
_GRANTED_OPERATIONS = frozenset({"send_input", "interrupt", "terminate", "tail_output", "resume"})


class ShadowSessionStateProjection(BaseModel):
    """Non-served projection with unsupported axes named explicitly."""

    model_config = ConfigDict(frozen=True)

    state_contract_version: int = STATE_CONTRACT_VERSION
    commit_seq: int
    mode: SessionMode
    disposition: SessionDispositionFacts
    launch: SessionLaunchFacts | None = None
    run: SessionRunFacts | None = None
    activity: SessionActivityFacts
    delegation: SessionDelegationFacts = Field(default_factory=SessionDelegationFacts)
    control: SessionControlFacts | None
    control_run_id: str | None = None
    fact_sources: dict[str, "FactHeadDiagnostic"] = Field(default_factory=dict)
    rejected_heads: int = 0
    rejected_activity_heads: int = 0
    rejected_delegation_heads: int = 0
    rejected_control_heads: int = 0
    unsupported_families: tuple[UnsupportedFactFamily, ...] = SHADOW_UNSUPPORTED_FAMILIES


class FactHeadDiagnostic(BaseModel):
    """Winning reducer coordinate used by the pure projection."""

    model_config = ConfigDict(frozen=True)

    family: Literal["activity", "delegation", "control"]
    subject_key: str
    source: str
    source_epoch: str
    evidence_hash: str
    observed_at: datetime
    valid_until: datetime
    updated_commit_seq: int | None = None


class ControlFactAuthorization(BaseModel):
    """Fail-closed authorization result for one exact reducer subject."""

    model_config = ConfigDict(frozen=True)

    allowed: bool
    reason: str | None = None
    control: SessionControlFacts | None = None
    run_id: str | None = None


def project_shadow_session_state_facts(
    *,
    session_id: str,
    commit_seq: int,
    catalog_facts: Mapping[str, Any],
    heads: Collection[Mapping[str, Any]],
    supported_operations: Collection[str] = (),
    now: datetime,
) -> ShadowSessionStateProjection:
    """Project durable and observed axes from one coherent catalog snapshot."""

    normalized_now = _aware(now, "now")

    durable_run_id = _active_run_id(catalog_facts)
    latest_run_id = _text(_mapping(catalog_facts.get("latest_run")).get("id"))
    console = _project_mode(catalog_facts) == "console"
    delegation_run_id = latest_run_id if console else durable_run_id
    # A Console process outlives its runs: every background-task wake opens a
    # new run under the same provider process, and between two wakes the latest
    # run has ended while the process is alive. Binding activity to the *open*
    # run discarded every observation in that gap, so the session read as if
    # nothing had ever been observed. Console activity binds to the latest run,
    # as its delegation already does; a machine assertion renews only an open
    # run's evidence, so an ended run's last word ages out instead of reading live.
    activity_run_id = latest_run_id if console else durable_run_id
    activity_head, rejected_activity = _effective_head(
        heads,
        session_id=session_id,
        family="activity",
        now=normalized_now,
        expected_run_id=activity_run_id,
        require_run_binding=True,
        retain_expired=True,
        asserted_at=_runtime_assertion(catalog_facts) if durable_run_id is not None or not console else None,
    )
    control_head, rejected_control = _effective_head(
        heads,
        session_id=session_id,
        family="control",
        now=normalized_now,
        expected_run_id=durable_run_id,
        require_run_binding=True,
        allowed_control_coordinates=_bound_control_coordinates(catalog_facts),
        control_assertions=_bound_control_assertions(catalog_facts),
    )
    delegation_head, rejected_delegation = _effective_head(
        heads,
        session_id=session_id,
        family="delegation",
        now=normalized_now,
        expected_run_id=delegation_run_id,
        require_run_binding=True,
        retain_expired=True,
    )
    fact_sources = {
        family: diagnostic
        for family, winner in (
            ("activity", activity_head),
            ("delegation", delegation_head),
            ("control", control_head),
        )
        if (diagnostic := _head_diagnostic(family, winner)) is not None
    }
    launch = _project_launch(catalog_facts)
    activity = _project_activity(activity_head, now=normalized_now)
    control = _project_control(control_head, supported_operations=set(supported_operations))
    return ShadowSessionStateProjection(
        commit_seq=commit_seq,
        mode=_project_mode(catalog_facts),
        disposition=_project_disposition(catalog_facts),
        launch=launch,
        # The run axis summarises the other evidence axes, so it is projected
        # from them rather than from `ended_at` alone.
        run=_project_run(catalog_facts, launch=launch, control=control, activity=activity, now=normalized_now),
        activity=activity,
        delegation=_project_delegation(
            delegation_head, now=normalized_now, children=_mapping(catalog_facts.get("delegation_children")), heads=heads
        ),
        control=control,
        control_run_id=_control_run_id(control_head),
        fact_sources=fact_sources,
        rejected_heads=rejected_activity + rejected_delegation + rejected_control,
        rejected_activity_heads=rejected_activity,
        rejected_delegation_heads=rejected_delegation,
        rejected_control_heads=rejected_control,
    )


def project_served_session_state_facts(
    *,
    session_id: str,
    commit_seq: int,
    catalog_facts: Mapping[str, Any],
    heads: Collection[Mapping[str, Any]],
    supported_operations: Collection[str],
    pending_interaction: SessionPendingInteractionFacts | None,
    transcript: SessionTranscriptFacts,
    host: SessionHostFacts,
    now: datetime,
) -> SessionStateFacts:
    """Project the full served contract from one bounded catalog snapshot."""

    shadow = project_shadow_session_state_facts(
        session_id=session_id,
        commit_seq=commit_seq,
        catalog_facts=catalog_facts,
        heads=heads,
        supported_operations=supported_operations,
        now=now,
    )
    served_mode = shadow.mode
    control = _served_control(
        shadow.control,
        mode=served_mode,
        run=shadow.run,
        delegation=shadow.delegation,
        catalog_facts=catalog_facts,
        supported_operations=set(supported_operations),
        resume=_resume_action_availability(
            session_id=session_id,
            provider=_text(_mapping(catalog_facts.get("catalog")).get("provider")),
            cwd=_text(_mapping(catalog_facts.get("catalog")).get("cwd")),
            provider_session_id=_text(_mapping(catalog_facts.get("resume")).get("provider_session_id")),
            mode=served_mode,
            run=shadow.run,
            delegation=shadow.delegation,
            console_control=_mapping(catalog_facts.get("console_control")),
            host=host,
            heads=heads,
            supported_operations=set(supported_operations),
            now=_aware(now, "now"),
        ),
    )
    catalog = _mapping(catalog_facts.get("catalog"))
    normalized_now = _aware(now, "now")
    activity = helm_activity_held_by_lease(
        shadow.activity,
        mode=served_mode,
        control=control,
        now=normalized_now,
        transcript_last_at=_optional_wire_datetime(catalog.get("last_activity_at"), "last_activity_at"),
    )
    delegation = shadow.delegation
    if (
        served_mode == "helm"
        and shadow.delegation.observed_at is not None
        and control.connection in {"connected", "degraded"}
        and control.valid_until is not None
        and control.valid_until > normalized_now
        and (
            shadow.delegation.state == "unknown"
            or (
                shadow.delegation.state == "pending"
                and shadow.delegation.valid_until is not None
                and shadow.delegation.valid_until < control.valid_until
            )
        )
    ):
        durable_run_id = _active_run_id(catalog_facts)
        delegation_head, _ = _effective_head(
            heads,
            session_id=session_id,
            family="delegation",
            now=normalized_now,
            expected_run_id=durable_run_id,
            require_run_binding=True,
            retain_expired=True,
        )
        delegation = _project_delegation(
            delegation_head,
            now=normalized_now,
            children=_mapping(catalog_facts.get("delegation_children")),
            heads=heads,
            lease_valid_until=control.valid_until,
        )
    delegation = _with_transcript_background_tasks(delegation, catalog_facts=catalog_facts, control=control, now=normalized_now)
    delegation = _with_active_child_sessions(delegation, catalog_facts=catalog_facts, now=normalized_now)
    turn = project_turn_facts(
        catalog.get("turn_state"),
        activity_state=activity.state,
        latest_run=catalog_facts.get("latest_run"),
        latest_console_turn=catalog_facts.get("latest_console_turn"),
    )
    return assemble_session_state_facts(
        mode=served_mode,
        disposition=shadow.disposition,
        launch=shadow.launch,
        run=shadow.run,
        activity=activity,
        delegation=delegation,
        control=control,
        pending_interaction=pending_interaction,
        transcript=transcript,
        host=host,
        commit_seq=commit_seq,
        last_console_result_at=_optional_wire_datetime(catalog.get("last_console_result_at"), "catalog.last_console_result_at"),
        last_console_result_outcome=_text(catalog.get("last_console_result_outcome")),
        last_read_at=_optional_wire_datetime(catalog.get("last_read_at"), "catalog.last_read_at"),
        done_at=_optional_wire_datetime(catalog.get("done_at"), "catalog.done_at"),
        last_user_input_at=_optional_wire_datetime(catalog.get("last_user_input_at"), "catalog.last_user_input_at"),
        turn=turn,
        provider_failure=project_provider_failure(
            catalog_facts.get("provider_facts"),
            turn_started_at=turn.started_at,
            last_user_input_at=_optional_wire_datetime(catalog.get("last_user_input_at"), "catalog.last_user_input_at"),
            slept=bool(catalog_facts.get("machine_sleeps")),
        ),
    )


# A Longhouse send is stamped by the server's clock and a failure by the
# provider's machine; this much skew never clears a failure the provider
# reported for that very send.
_SEND_CLOCK_SKEW = timedelta(seconds=5)


def _exit_code(value: str | None) -> int | None:
    if value is None or not value.startswith("exit_"):
        return None
    try:
        return int(value.removeprefix("exit_"))
    except ValueError:
        return None


def _provider_crashed(end_reason: str | None, exit_status: str | None, terminal_state: str | None) -> bool:
    """Whether a terminal provider's process died on its own: killed by a signal, or exited with an error.

    Only an end nobody asked for counts. A person closing the provider
    (`user_closed`), a stop from Longhouse (`remote_terminate`) and a run that
    reported its own outcome are not crashes, and neither is a provider ended
    by a deliberate signal.
    """

    if terminal_state in {"run_completed", "run_failed", "run_cancelled"}:
        return False
    if end_reason == "provider_exit":
        return True
    if end_reason not in {"provider_signal", "process_gone"} and _exit_code(end_reason) is None:
        return False
    # An exit code alone says the provider was killed only when it is a signal's.
    code = _exit_code(exit_status) if _exit_code(exit_status) is not None else _exit_code(end_reason)
    return code is not None and code > 128 and code - 128 not in DELIBERATE_SIGNALS


def project_provider_failure(
    provider_facts: object,
    *,
    turn_started_at: datetime | None,
    last_user_input_at: datetime | None,
    slept: bool = False,
) -> ProviderFailureFacts | None:
    """The provider failure the session is left on, read from its transcript facts.

    The newest `step.api_error` counts until something happens after it: a
    successful model step (`step.usage`), or a newer message (typed in the
    terminal, which the transcript dates, or sent from Longhouse) that starts
    another turn. If that turn fails too, its own error is the newer one. A
    provider that stays open after a failure (a Helm TUI, a Shadow session)
    reports no run end, so this is the only record that the last thing it did
    was fail.
    """

    from zerg.services.provider_failure import describe_failure

    facts = provider_facts_from_rows(provider_facts)

    def newest(kind: str) -> dict[str, Any] | None:
        matching = [fact for fact in facts if fact["kind"] == kind]
        return max(matching, key=lambda fact: (fact["at"], fact.get("source_position") or 0), default=None)

    error = newest("step.api_error")
    if error is None:
        return None
    usage = newest("step.usage")
    if usage is not None and (usage["at"], usage.get("source_position") or 0) > (error["at"], error.get("source_position") or 0):
        return None
    newer_input = [
        _aware(turn_started_at, "turn_started_at") if turn_started_at is not None else None,
        _aware(last_user_input_at, "last_user_input_at") - _SEND_CLOCK_SKEW if last_user_input_at is not None else None,
    ]
    if any(at is not None and at > error["at"] for at in newer_input):
        return None
    payload = error.get("payload") or {}
    words = " ".join(str(payload.get(key) or "") for key in ("error", "details", "error_type", "code"))
    return ProviderFailureFacts(
        # The catalog found this error inside a sleep of the session's machine
        # (`machine_sleeps`): that decides it, as on the timeline row.
        failure_class=describe_failure(words, status_code=payload.get("status_code"), slept=slept)["failure_class"],
        observed_at=error["at"],
    )


def project_turn_facts(
    turn_state: Any,
    *,
    activity_state: str | None = None,
    latest_run: Any = None,
    latest_console_turn: Any = None,
) -> SessionTurnFacts:
    """The served turn axis from the session row's folded turn state.

    ``sessions.turn_state.turn_at_us`` retains the last sealed turn start across
    idle gaps. A background-task wake advances it only once the model's reply
    seals (storage_v2.turn_state); until then the folded ``wake_at_us`` stands
    in while the activity axis says the model is working. Also advance
    ``started_at`` to an active Console turn's ``created_at`` or a newer active
    run's ``started_at`` so the detail clock never displays the previous turn's
    duration during a fresh turn or wake.
    """

    state = decode_turn_json(turn_state)
    started_at = turn_time(state.get("turn_at_us")) if state is not None else None
    if state is not None and state.get("ended") and activity_state in {"thinking", "executing"}:
        # The last sealed turn ended and the model is working again: a wake
        # whose own records have not sealed yet. Start at the notification.
        wake_at = turn_time(state.get("wake_at_us"))
        if wake_at is not None and (started_at is None or wake_at > started_at):
            started_at = wake_at
    console_turn = _mapping(latest_console_turn)
    if _text(console_turn.get("state")) in {"starting", "active", "draining"}:
        console_started_at = _optional_wire_datetime(console_turn.get("created_at"), "latest_console_turn.created_at")
        if console_started_at is not None and (started_at is None or console_started_at > started_at):
            started_at = console_started_at
    if activity_state in {"thinking", "executing"}:
        run_started_at = _optional_wire_datetime(_mapping(latest_run).get("started_at"), "latest_run.started_at")
        if run_started_at is not None and (started_at is None or run_started_at > started_at):
            started_at = run_started_at
    if state is None:
        return SessionTurnFacts(started_at=started_at)
    open_calls = state.get("open")
    calls = [call for call in open_calls if isinstance(call, Mapping)] if isinstance(open_calls, list) else None
    lead = calls[0] if calls else None
    lead_tool = _text(lead.get("tool")) if lead is not None else None
    lead_id = _text(lead.get("id")) if lead is not None else None
    return SessionTurnFacts(
        started_at=started_at,
        active_call_count=len(calls) if calls is not None else None,
        lead_call=(
            SessionToolCall(
                tool_call_id=lead_id,
                tool=lead_tool,
                status=tool_status_phrase(lead_tool) or "Working",
                headline=_text(lead.get("intent")),
                started_at=turn_time(lead.get("at_us")),
            )
            if lead is not None and lead_id is not None and lead_tool is not None
            else None
        ),
    )


def authorize_exact_control_fact(
    *,
    session_id: str,
    run_id: str,
    provider: str,
    connection_id: str,
    lease_generation: str,
    operation: Literal["send_input", "interrupt", "terminate"],
    heads: Collection[Mapping[str, Any]],
    supported_operations: Collection[str],
    now: datetime,
    asserted_at: datetime | None = None,
) -> ControlFactAuthorization:
    """Authorize from the exact bound control subject, never a session-wide winner."""

    expected_subject = f"connection:{connection_id}:{lease_generation}"
    exact_heads = [head for head in heads if head.get("family") == "control" and head.get("subject_key") == expected_subject]
    if not exact_heads:
        return ControlFactAuthorization(allowed=False, reason="control_head_missing")
    winner, rejected = _effective_head(
        exact_heads,
        session_id=session_id,
        family="control",
        now=_aware(now, "now"),
        asserted_at=_aware(asserted_at, "asserted_at") if asserted_at is not None else None,
    )
    if rejected:
        return ControlFactAuthorization(allowed=False, reason="control_head_rejected")
    if winner is None:
        return ControlFactAuthorization(allowed=False, reason="lease_expired")
    _head, value, _observed_at, _valid_until = winner
    if (
        _text(value.get("provider")) != provider
        or _text(value.get("run_id")) != run_id
        or _text(value.get("connection_id")) != connection_id
        or _text(value.get("lease_generation")) != lease_generation
    ):
        return ControlFactAuthorization(allowed=False, reason="identity_diverged")
    if operation not in supported_operations:
        return ControlFactAuthorization(allowed=False, reason="unsupported")
    control = _project_control(winner, supported_operations=set(supported_operations))
    if control is None:
        return ControlFactAuthorization(allowed=False, reason="control_head_missing")
    action = getattr(control.actions, operation)
    if action.state != "available":
        return ControlFactAuthorization(
            allowed=False,
            reason=action.reason or "control_unavailable",
            control=control,
            run_id=_control_run_id(winner),
        )
    return ControlFactAuthorization(
        allowed=True,
        control=control,
        run_id=_control_run_id(winner),
    )


def _served_control(
    observed: SessionControlFacts | None,
    *,
    mode: SessionMode,
    catalog_facts: Mapping[str, Any],
    supported_operations: set[str],
    resume: SessionActionAvailability,
    run: SessionRunFacts | None,
    delegation: SessionDelegationFacts,
) -> SessionControlFacts:
    def availability(available: bool, reason: str) -> SessionActionAvailability:
        if available:
            return SessionActionAvailability(state="available")
        return SessionActionAvailability(state="unavailable", reason=reason)

    branch = _branch_action_availability(
        catalog_facts,
        resume=resume,
        supported_operations=supported_operations,
    )
    console_control = _mapping(catalog_facts.get("console_control"))
    console_projection = ConsoleControlProjection.from_catalog_facts(console_control)
    parked_invocation_pending = (
        mode == "console"
        and console_projection.turn_state == "idle"
        and run is not None
        and run.id is not None
        and run.lifecycle == "ended"
        and delegation.state == "pending"
        and delegation.count > 0
    )
    interrupt_available = console_projection.can_interrupt_active_turn or (
        parked_invocation_pending and console_projection.machine_online and console_projection.invocation_close_adapter_available
    )
    interrupt_unavailable_reason = console_projection.interrupt_unavailable_reason
    if parked_invocation_pending and console_projection.machine_online and not console_projection.invocation_close_adapter_available:
        interrupt_unavailable_reason = "unsupported"
    ended_helm_continuable = (
        mode == "helm" and run is not None and run.lifecycle == "ended" and _project_disposition(catalog_facts).state == "open"
    )
    resume_facts = _mapping(catalog_facts.get("resume"))
    shadow_import = mode == "shadow" and run is None and resume_facts.get("shadow_import") is True
    import_blocker = _text(resume_facts.get("blocked_by")) if shadow_import else None
    start_turn_eligible = mode == "console" or ended_helm_continuable or shadow_import
    start_turn = availability(
        start_turn_eligible and not import_blocker and console_projection.can_start_turn,
        (import_blocker or console_projection.start_turn_blocked_by or "start_turn_unavailable" if start_turn_eligible else "not_console"),
    )
    reattach_available, reattach_reason = _durable_action_availability(
        catalog_facts,
        mode=mode,
        supported_operations=supported_operations,
        operation="reattach",
        run=run,
        observed=observed,
    )
    if mode == "console":
        return SessionControlFacts(
            ownership="owned",
            connection=console_projection.connection,
            control_plane=_durable_control_plane(catalog_facts),
            actions=SessionControlActions(
                start_turn=start_turn,
                send_input=availability(False, "use_start_turn"),
                interrupt=availability(interrupt_available, interrupt_unavailable_reason),
                terminate=availability(False, "unsupported"),
                reattach=availability(False, "not_helm"),
                resume=resume,
                branch=branch,
            ),
        )
    if observed is not None:
        reattach = availability(
            observed.connection != "connected" and reattach_available,
            "already_connected" if observed.connection == "connected" else reattach_reason,
        )
        return observed.model_copy(
            update={
                "control_plane": _control_plane_for_observation(catalog_facts, observed),
                "actions": observed.actions.model_copy(
                    update={"start_turn": start_turn, "reattach": reattach, "resume": resume, "branch": branch},
                ),
            }
        )

    owned = mode in {"helm", "console"}
    connection = "not_applicable" if mode in {"shadow", "console"} else "unknown"
    unavailable_reason = "observe_only" if not owned else "control_unknown"
    reattach = availability(mode == "helm" and reattach_available, reattach_reason)
    return SessionControlFacts(
        ownership="owned" if owned else "unowned",
        connection=connection,
        control_plane=_durable_control_plane(catalog_facts),
        actions=SessionControlActions(
            start_turn=start_turn,
            send_input=availability(False, unavailable_reason),
            interrupt=availability(False, unavailable_reason),
            terminate=availability(False, unavailable_reason),
            reattach=reattach,
            resume=resume,
            branch=branch,
        ),
    )


def _branch_action_availability(
    catalog_facts: Mapping[str, Any],
    *,
    resume: SessionActionAvailability,
    supported_operations: set[str],
) -> SessionActionAvailability:
    """Whether this session can be branched, as one served fact.

    Strictly narrower than Resume, and deliberately computed here rather than in
    the endpoint that acts on it: two implementations of "can this be branched"
    would eventually disagree, and the visible symptom would be a button that
    offers something the server refuses.
    """

    if resume.state != "available":
        return SessionActionAvailability(state="unavailable", reason=resume.reason or "resume_unavailable")
    # Resuming a conversation and forking one are different provider surfaces;
    # a build can do the first without the second.
    if "fork_thread" not in supported_operations:
        return SessionActionAvailability(state="unavailable", reason="fork_unsupported")
    # A branch is a Console session, which always runs in the provider's most
    # permissive mode whatever the parent ran under, so the parent's posture
    # does not matter. An unrecorded source is still unknown: the stored posture
    # is non-null with a default and manufactured in more than one place.
    catalog = _mapping(catalog_facts.get("catalog"))
    if not _text(catalog.get("permission_mode_source")):
        return SessionActionAvailability(state="unavailable", reason="permission_mode_unknown")
    return SessionActionAvailability(state="available")


def _durable_action_availability(
    catalog_facts: Mapping[str, Any],
    *,
    mode: SessionMode,
    supported_operations: set[str],
    operation: Literal["reattach"],
    run: SessionRunFacts | None = None,
    observed: SessionControlFacts | None = None,
) -> tuple[bool, str]:
    if mode != "helm" or operation not in supported_operations:
        return False, "unsupported" if operation not in supported_operations else "not_helm"
    if observed is None and run is not None and run.lifecycle in ("starting", "running"):
        return False, "run_active"
    latest_run_id = _text(_mapping(catalog_facts.get("latest_run")).get("id"))
    saw_attached = False
    for value in catalog_facts.get("connections") or ():
        connection = _mapping(value)
        if connection.get("released_at") is not None:
            continue
        conn_run_id = _text(connection.get("run_id"))
        if latest_run_id is not None and conn_run_id is not None and conn_run_id != latest_run_id:
            continue
        state = (_text(connection.get("state")) or "").lower()
        if state in {"released", "ended"}:
            continue
        if observed is None and state == "attached":
            saw_attached = True
            continue
        if bool(connection.get("can_resume")):
            return True, "reattach_available"
    if saw_attached:
        return False, "already_connected"
    return False, f"{operation}_unavailable"


#: How long a retained-contract observation stays usable after it expires.
#: Far longer than the engine needs to re-observe every contract, and far
#: shorter than "forever", which is what would turn a deleted contract into a
#: permanent false Resume.
CONTINUATION_RETENTION = timedelta(hours=12)


def _resume_action_availability(
    *,
    session_id: str,
    provider: str | None,
    cwd: str | None,
    provider_session_id: str | None,
    mode: SessionMode,
    run: SessionRunFacts | None,
    host: SessionHostFacts,
    heads: Collection[Mapping[str, Any]],
    supported_operations: set[str],
    now: datetime,
    delegation: SessionDelegationFacts | None = None,
    console_control: Mapping[str, Any] | None = None,
) -> SessionActionAvailability:
    if mode not in {"helm", "console"}:
        return SessionActionAvailability(state="unavailable", reason="not_helm")
    if "resume" not in supported_operations:
        return SessionActionAvailability(state="unavailable", reason="unsupported")
    # Unknown evidence permits command preparation, not a second owner.
    # Native Resume admission still revalidates the contract and ownership.
    if run is not None and run.lifecycle in ("starting", "running"):
        return SessionActionAvailability(state="unavailable", reason="run_active")
    if mode == "console":
        turn_state = _text(_mapping(console_control).get("turn_state")) or "idle"
        if turn_state != "idle":
            return SessionActionAvailability(state="unavailable", reason="run_active")
        if (
            run is not None
            and run.lifecycle == "ended"
            and delegation is not None
            and delegation.state == "pending"
            and delegation.count > 0
        ):
            return SessionActionAvailability(state="unavailable", reason="console_invocation_parked")
    if host.state in {"offline", "stale"}:
        return SessionActionAvailability(state="unavailable", reason="machine_offline")
    if host.state == "unknown":
        return SessionActionAvailability(state="unavailable", reason="machine_unknown")
    # A retained launch contract is a statement about files that still exist on
    # the machine, not a liveness signal. Its observation carries a 20-minute
    # `valid_until`, and the machine re-observes it every heartbeat — but the
    # heartbeat's reducer identity budget is shared across seven fact families,
    # so a machine with hundreds of contracts cannot refresh them all in one
    # payload. Dropping the expired head made Resume report `contract_missing`
    # for sessions whose contract, workspace, provider binary and rollout were
    # all still present, which is the opposite of what
    # `managed-provider-crash-recovery.md` decided.
    #
    # Retain the last observation instead — but only for a bounded horizon.
    # Deleting a contract is silent: the scanner emits observations for files
    # that exist and nothing at all for one that is gone, so an unbounded
    # retention would keep offering Resume forever on a contract the machine
    # removed. The horizon is what makes absence meaningful. The machine is
    # known to be online by this point (`host.state` is checked above) and the
    # engine sweeps its whole identity budget in a bounded number of heartbeats,
    # so an observation this old means the contract itself is gone.
    winner, _rejected = _effective_head(
        heads,
        session_id=session_id,
        family="continuation",
        now=now,
        retain_expired=True,
    )
    if winner is None:
        return SessionActionAvailability(state="unavailable", reason="contract_missing")
    _head, value, observed_at, _valid_until = winner
    if now - observed_at > CONTINUATION_RETENTION:
        return SessionActionAvailability(state="unavailable", reason="contract_missing")
    if provider is None or _text(value.get("provider")) != provider:
        return SessionActionAvailability(state="unavailable", reason="provider_incompatible")
    if _text(value.get("contract_state")) != "valid":
        return SessionActionAvailability(
            state="unavailable",
            reason=_text(value.get("unavailable_reason")) or "contract_invalid",
        )
    if cwd is None or _text(value.get("cwd")) != cwd:
        return SessionActionAvailability(state="unavailable", reason="workspace_mismatch")
    if provider_session_id is None or _text(value.get("provider_session_id")) != provider_session_id:
        return SessionActionAvailability(state="unavailable", reason="provider_identity_mismatch")
    return SessionActionAvailability(state="available")


def _control_plane_for_observation(
    catalog_facts: Mapping[str, Any],
    observed: SessionControlFacts,
) -> str | None:
    for value in catalog_facts.get("connections") or ():
        connection = _mapping(value)
        if (
            _text(connection.get("adapter_connection_id")) == observed.connection_id
            and _text(connection.get("lease_generation")) == observed.lease_generation
        ):
            return _text(connection.get("control_plane"))
    return None


def _durable_control_plane(catalog_facts: Mapping[str, Any]) -> str | None:
    for value in reversed(tuple(catalog_facts.get("connections") or ())):
        connection = _mapping(value)
        if connection.get("released_at") is None:
            control_plane = _text(connection.get("control_plane"))
            if control_plane is not None:
                return control_plane
    return None


def _mapping(value: Any) -> Mapping[str, Any]:
    return value if isinstance(value, Mapping) else {}


def _text(value: Any) -> str | None:
    normalized = str(value or "").strip()
    return normalized or None


def _project_mode(catalog_facts: Mapping[str, Any]) -> SessionMode:
    catalog = _mapping(catalog_facts.get("catalog"))
    readiness = _mapping(catalog_facts.get("readiness"))
    run = _mapping(catalog_facts.get("latest_run"))
    origin_kind = _text(catalog.get("origin_kind"))
    launch_surface = _text(catalog.get("launch_surface"))
    execution_lifetime = _text(readiness.get("execution_lifetime"))
    launch_origin = _text(run.get("launch_origin"))
    has_run = _text(run.get("id")) is not None
    connections = catalog_facts.get("connections")
    owns_control = isinstance(connections, list) and any(
        _text(_mapping(connection).get("acquisition_kind")) in {"spawned_control", "adopted_control"} for connection in connections
    )

    # Mode is a property of the latest run when one exists, with birth provenance
    # as fallback for empty Console sessions or legacy un-backfilled rows.
    if has_run:
        if launch_origin == "console_turn":
            return "console"
        if launch_origin == "longhouse_continued":
            return "helm"
        if launch_origin == "longhouse_spawned":
            return "helm" if _text(run.get("ended_at")) is None or origin_kind != "console" else "console"
    if execution_lifetime == "live_control" or owns_control:
        return "helm"
    if origin_kind == "console" or execution_lifetime == "one_shot" or launch_surface in {"web", "ios", "api"}:
        return "console"
    return "shadow"


def _project_disposition(catalog_facts: Mapping[str, Any]) -> SessionDispositionFacts:
    catalog = _mapping(catalog_facts.get("catalog"))
    closed_at = _optional_wire_datetime(catalog.get("closed_at"), "catalog.closed_at")
    if closed_at is None:
        return SessionDispositionFacts(state="open")
    return SessionDispositionFacts(
        state="closed",
        closed_at=closed_at,
        close_reason=_text(catalog.get("close_reason")) or "user_closed",
    )


def _project_launch(catalog_facts: Mapping[str, Any]) -> SessionLaunchFacts | None:
    readiness = _mapping(catalog_facts.get("readiness"))
    raw_state = _text(readiness.get("state"))
    state = {
        "pending": "pending",
        "dispatched": "dispatched",
        "failed": "failed",
        "adopted": "adopted",
        "abandoned": "abandoned",
    }.get(raw_state)
    if state is None:
        return None
    return SessionLaunchFacts(
        state=state,
        error_code=_text(readiness.get("error_code")),
        error_message=_text(readiness.get("error_message")),
    )


def _run_evidence_is_current(
    *,
    control: SessionControlFacts | None,
    activity: SessionActivityFacts | None,
    launch: SessionLaunchFacts | None,
    now: datetime,
) -> bool:
    """Whether any evidence axis still claims this run is executing.

    The run row is a record; this is the claim. `ended_at` says a run was
    observed to end, and absence of it says only that no end was observed -- a
    run whose attachment lease, activity window and launch attempt have all
    lapsed is `unknown`, not `running`.
    """

    if (
        control is not None
        and control.valid_until is not None
        and control.valid_until > now
        and control.connection in {"connected", "degraded"}
    ):
        return True
    if (
        activity is not None
        and activity.valid_until is not None
        and activity.valid_until > now
        and activity.state in {"thinking", "executing", "blocked"}
    ):
        return True
    return launch is not None and launch.state in {"pending", "dispatched"}


def _project_run(
    catalog_facts: Mapping[str, Any],
    *,
    launch: SessionLaunchFacts | None,
    control: SessionControlFacts | None = None,
    activity: SessionActivityFacts | None = None,
    now: datetime | None = None,
) -> SessionRunFacts | None:
    run = _mapping(catalog_facts.get("latest_run"))
    run_id = _text(run.get("id"))
    if run_id is None:
        if launch is not None and launch.state in {"pending", "dispatched"}:
            catalog = _mapping(catalog_facts.get("catalog"))
            return SessionRunFacts(
                lifecycle="starting",
                started_at=_optional_wire_datetime(catalog.get("started_at"), "catalog.started_at"),
            )
        return None
    started_at = _optional_wire_datetime(run.get("started_at"), "latest_run.started_at")
    ended_at = _optional_wire_datetime(run.get("ended_at"), "latest_run.ended_at")
    console_turn_state = _text(_mapping(catalog_facts.get("console_control")).get("turn_state"))
    if ended_at is not None:
        lifecycle = "ended"
    elif _project_mode(catalog_facts) == "console":
        # Console has no local process, so a machine's process snapshot can never
        # judge it: its ownership horizon is the dispatch's own turn state. An
        # expired turn is an unknown outcome, never an ended run -- Console runs
        # end through a terminal turn result.
        if console_turn_state in {"queued", "starting"}:
            lifecycle = "starting"
        elif console_turn_state in {"active", "draining"}:
            lifecycle = "running"
        else:
            lifecycle = "unknown"
    elif now is not None and _run_evidence_is_current(control=control, activity=activity, launch=launch, now=now):
        lifecycle = "running"
    else:
        lifecycle = "unknown"
    end_reason: str | None = None
    if ended_at is not None:
        exit_status = _text(run.get("exit_status"))
        runtime = _mapping(catalog_facts.get("runtime"))
        runtime_run_id = _text(runtime.get("run_id"))
        runtime_terminal_state = _text(runtime.get("terminal_state"))
        runtime_terminal_reason = _text(runtime.get("terminal_reason"))
        if (runtime_run_id is None or runtime_run_id == run_id) and runtime_terminal_state in (
            RUN_END_TERMINAL_STATES | RUN_TERMINAL_STATES
        ):
            if (
                runtime_terminal_state == "run_failed"
                and runtime_terminal_reason in {None, "run_failed", "failed"}
                and failure_class_of_code(exit_status) is not None
            ):
                # A failed run whose adapter named no reason: the end reason is
                # the provider failure its words were classified as at the
                # terminal (`_exit_status_for_terminal`), so the headline says
                # which, not just "Run failed".
                end_reason = exit_status
            elif runtime_terminal_state == "run_failed" and runtime_terminal_reason not in FAILED_RUN_END_REASONS:
                end_reason = "run_failed"
            elif runtime_terminal_state == "run_completed":
                end_reason = (
                    runtime_terminal_reason if runtime_terminal_reason in {"run_completed", "exit_0"} else exit_status or "run_completed"
                )
            elif runtime_terminal_reason is not None:
                end_reason = runtime_terminal_reason
            else:
                end_reason = exit_status or runtime_terminal_state
        else:
            end_reason = exit_status
        if _project_mode(catalog_facts) != "console" and _provider_crashed(end_reason, exit_status, runtime_terminal_state):
            end_reason = "provider_crashed"
    return SessionRunFacts(
        id=run_id,
        lifecycle=lifecycle,
        started_at=started_at,
        ended_at=ended_at,
        end_reason=end_reason,
    )


def _runtime_assertion(catalog_facts: Mapping[str, Any]) -> datetime | None:
    """When the Machine Agent last vouched for this session's state.

    Prefers the canonical ``activity_asserted_at`` clock from
    ``live_session_state`` and falls back to ``runtime.last_asserted_at`` when
    newer or when a synthetic test snapshot only carries the runtime DTO.
    """

    candidates: list[datetime] = []
    for raw, field_name in (
        (catalog_facts.get("activity_asserted_at"), "activity_asserted_at"),
        (_mapping(catalog_facts.get("runtime")).get("last_asserted_at"), "runtime.last_asserted_at"),
    ):
        if raw is None or raw == "":
            continue
        try:
            parsed = _optional_wire_datetime(raw, field_name)
        except ValueError:
            continue
        if parsed is not None:
            candidates.append(parsed)
    return max(candidates) if candidates else None


def _effective_head(
    heads: Collection[Mapping[str, Any]],
    *,
    session_id: str,
    family: Literal["activity", "delegation", "control", "continuation"],
    now: datetime,
    expected_run_id: str | None = None,
    require_run_binding: bool = False,
    allowed_control_coordinates: set[tuple[str, str, str]] | None = None,
    retain_expired: bool = False,
    asserted_at: datetime | None = None,
    control_assertions: Mapping[tuple[str, str, str], tuple[str, datetime]] | None = None,
) -> tuple[tuple[Mapping[str, Any], dict[str, Any], datetime, datetime] | None, int]:
    candidates: list[tuple[tuple[Any, ...], Mapping[str, Any], dict[str, Any], datetime, datetime]] = []
    rejected = 0
    for head in heads:
        if head.get("family") != family:
            continue
        try:
            value = _head_value(head, family=family, session_id=session_id)
            authority_class = value.get("authority_class")
            if not isinstance(authority_class, str):
                raise ValueError(f"unsupported {family} authority_class")
            rank = _AUTHORITY_RANK.get((family, authority_class))
            if rank is None:
                raise ValueError(f"unsupported {family} authority_class")
            observed_at = _wire_datetime(value.get("observed_at"), "observed_at")
            run_id = _text(value.get("run_id"))
            if require_run_binding and (expected_run_id is None or run_id != expected_run_id):
                raise ValueError(f"{family} run_id is not bound to the durable latest run")
            effective_asserted_at = asserted_at
            if family == "control":
                coordinate = (
                    run_id or "",
                    _text(value.get("connection_id")) or "",
                    _text(value.get("lease_generation")) or "",
                )
                if allowed_control_coordinates is not None and coordinate not in allowed_control_coordinates:
                    raise ValueError("control identity is not bound to a durable connection")
                if effective_asserted_at is None and control_assertions is not None:
                    assertion = control_assertions.get(coordinate)
                    head_state = (_text(value.get("state")) or "").lower()
                    if assertion is not None and assertion[0] == head_state and head_state in {"attached", "degraded"}:
                        effective_asserted_at = assertion[1]
            valid_until = _valid_until(
                family,
                head=head,
                value=value,
                observed_at=observed_at,
                asserted_at=effective_asserted_at,
            )
        except (TypeError, ValueError):
            rejected += 1
            continue
        fresh = valid_until > now
        if not fresh and not retain_expired:
            continue
        stable_coordinate = (
            str(head.get("source") or ""),
            str(head.get("source_epoch") or ""),
            str(head.get("evidence_hash") or ""),
        )
        # Freshness dominates source authority. If every activity candidate is
        # expired, callers may retain the strongest latest observation as
        # historical evidence without treating it as current activity.
        candidates.append(((fresh, rank, observed_at, stable_coordinate), head, value, observed_at, valid_until))
    if not candidates:
        return None, rejected
    _key, head, value, observed_at, valid_until = max(candidates, key=lambda candidate: candidate[0])
    return (head, value, observed_at, valid_until), rejected


def _active_run_id(catalog_facts: Mapping[str, Any]) -> str | None:
    latest_run = _mapping(catalog_facts.get("latest_run"))
    if latest_run.get("ended_at") is not None:
        return None
    return _text(latest_run.get("id"))


def _bound_control_coordinates(catalog_facts: Mapping[str, Any]) -> set[tuple[str, str, str]]:
    connections = catalog_facts.get("connections")
    if not isinstance(connections, list):
        return set()
    coordinates: set[tuple[str, str, str]] = set()
    for connection in connections:
        row = _mapping(connection)
        # A binding is usable only while the durable connection remains open.
        # `released_at` is authoritative, while terminal state protects older
        # rows that predate that marker. This keeps late old-run heads from
        # competing with the current run even if the reducer retained them.
        if row.get("released_at") is not None or (_text(row.get("state")) or "").lower() in {"released", "ended"}:
            continue
        coordinate = (
            _text(row.get("run_id")) or "",
            _text(row.get("adapter_connection_id")) or "",
            _text(row.get("lease_generation")) or "",
        )
        if all(coordinate):
            coordinates.add(coordinate)
    return coordinates


def _bound_control_assertions(
    catalog_facts: Mapping[str, Any],
) -> dict[tuple[str, str, str], tuple[str, datetime]]:
    connections = catalog_facts.get("connections")
    if not isinstance(connections, list):
        return {}
    assertions: dict[tuple[str, str, str], tuple[str, datetime]] = {}
    for connection in connections:
        row = _mapping(connection)
        state = (_text(row.get("state")) or "").lower()
        if row.get("released_at") is not None or state in {"released", "ended"}:
            continue
        coordinate = (
            _text(row.get("run_id")) or "",
            _text(row.get("adapter_connection_id")) or "",
            _text(row.get("lease_generation")) or "",
        )
        if not all(coordinate):
            continue
        try:
            last_health_at = _optional_wire_datetime(row.get("last_health_at"), "connections.last_health_at")
        except ValueError:
            continue
        if last_health_at is not None:
            assertions[coordinate] = (state, last_health_at)
    return assertions


def _project_activity(
    winner: tuple[Mapping[str, Any], dict[str, Any], datetime, datetime] | None,
    *,
    now: datetime,
) -> SessionActivityFacts:
    if winner is None:
        return SessionActivityFacts(state="unknown")
    head, value, observed_at, valid_until = winner
    raw_kind = str(value.get("raw_kind") or value.get("kind") or "").strip() or None
    state = _ACTIVITY_STATE.get(str(value.get("kind") or ""), "unknown") if valid_until > now else "unknown"
    return SessionActivityFacts(
        state=state,
        raw_kind=raw_kind,
        tool=str(value.get("tool_name") or "").strip() or None,
        source=str(head.get("source") or "").strip() or None,
        observed_at=observed_at,
        valid_until=valid_until,
    )


_AGENT_DELEGATION_KINDS = frozenset({"subagent", "agent", "teammate", "workflow"})


def _merge_native_progress(
    existing: Mapping[str, Any] | None,
    companion: Mapping[str, Any] | None,
) -> dict[str, Any] | None:
    """Merge two native_progress dicts, letting the newer observation win."""
    if not isinstance(companion, Mapping):
        return dict(existing) if isinstance(existing, Mapping) else None
    if not isinstance(existing, Mapping):
        return dict(companion)
    existing_at = _optional_wire_datetime(existing.get("observed_at"), "native_progress.observed_at")
    comp_at = _optional_wire_datetime(companion.get("observed_at"), "native_progress.observed_at")
    if comp_at is not None and (existing_at is None or comp_at > existing_at):
        merged = dict(existing)
        merged.update({k: v for k, v in companion.items() if v is not None})
        return merged
    merged = dict(companion)
    merged.update({k: v for k, v in existing.items() if v is not None})
    return merged


def _enrich_item_from_companion(item: Mapping[str, Any], companion: Mapping[str, Any]) -> dict[str, Any]:
    updated = dict(item)
    comp_kind = companion.get("kind")
    if updated.get("kind") == "other" and isinstance(comp_kind, str) and comp_kind and comp_kind != "other":
        updated["kind"] = comp_kind
    for field in ("description", "parent_tool_call_id", "agent_type", "model", "is_fork", "parent_agent_id", "spawn_depth"):
        if updated.get(field) is None and companion.get(field) is not None:
            updated[field] = companion[field]
    merged_progress = _merge_native_progress(
        updated.get("native_progress") if isinstance(updated.get("native_progress"), Mapping) else None,
        companion.get("native_progress") if isinstance(companion.get("native_progress"), Mapping) else None,
    )
    if merged_progress is not None:
        updated["native_progress"] = merged_progress
    return updated


def _companion_delegation_heads(
    *,
    registry: Mapping[str, Any],
    heads: Collection[Mapping[str, Any]],
    now: datetime,
) -> list[tuple[datetime, bool, Mapping[str, Any], Mapping[str, Any]]]:
    """Return same-run companion delegation heads as (observed_at, is_fresh, head, value)."""
    registry_source = registry.get("source")
    registry_run_id = registry.get("run_id")
    registry_provider = registry.get("provider")
    registry_session_id = registry["session_id"]
    companions: list[tuple[datetime, bool, Mapping[str, Any], Mapping[str, Any]]] = []
    for head in heads:
        if head.get("family") != "delegation" or head.get("source") == registry_source:
            continue
        try:
            comp_value = _head_value(head, family="delegation", session_id=registry_session_id)
            comp_at = _wire_datetime(comp_value.get("observed_at"), "observed_at")
        except (ValueError, TypeError, KeyError):
            continue
        try:
            comp_valid_until = _valid_until("delegation", head=head, value=comp_value, observed_at=comp_at)
            is_fresh = comp_valid_until > now
        except (ValueError, TypeError, KeyError):
            is_fresh = False
        if (
            comp_value.get("run_id") == registry_run_id
            and comp_value.get("provider") == registry_provider
            and comp_value.get("authority_class") == "provider_runtime"
            and head.get("source_epoch") == registry_run_id
        ):
            companions.append((comp_at, is_fresh, head, comp_value))
    companions.sort(key=lambda entry: entry[0])
    return companions


def _enrich_recent_items_with_companions(
    recent_items: list[dict[str, Any]],
    *,
    companions: Collection[tuple[datetime, bool, Mapping[str, Any], Mapping[str, Any]]],
) -> list[dict[str, Any]]:
    if not recent_items or not companions:
        return [dict(it) for it in recent_items]
    companion_by_id: dict[str, Mapping[str, Any]] = {}
    for _comp_at, _fresh, _head, comp_value in companions:
        for seq_key in ("items", "recent_items"):
            for comp_item in comp_value.get(seq_key) or []:
                if isinstance(comp_item, Mapping) and isinstance(comp_item.get("id"), str):
                    companion_by_id[comp_item["id"]] = comp_item
    enriched: list[dict[str, Any]] = []
    for item in recent_items:
        comp = companion_by_id.get(str(item.get("id") or ""))
        enriched.append(_enrich_item_from_companion(item, comp) if comp else dict(item))
    return enriched


def _registry_items_with_lifecycle(
    items: list[dict[str, Any]],
    *,
    registry: Mapping[str, Any],
    observed_at: datetime,
    heads: Collection[Mapping[str, Any]],
    now: datetime,
    companions: Collection[tuple[datetime, bool, Mapping[str, Any], Mapping[str, Any]]] | None = None,
) -> list[dict[str, Any]]:
    """Fold exact child edges and companion same-run metadata without renewing membership."""
    registry_source = registry.get("source")
    registry_run_id = registry.get("run_id")
    registry_provider = registry.get("provider")
    registry_session_id = registry["session_id"]

    # When two runtime producers observe the same run (e.g. `claude_console`
    # stdout snapshots and `claude_hook` Stop/task snapshots), the fresher
    # snapshot owns agent membership while a companion snapshot for the same run
    # may carry richer typing/lineage metadata (kind, parent_tool_call_id,
    # parent_agent_id, spawn_depth, agent_type, model, native_progress).
    # In addition, `claude_hook` only tracks agents (`sync_agents`), so when it
    # wins over a fresh `claude_console` snapshot we preserve live non-agent
    # items (commands, monitors) from `claude_console` unless retired.
    companion_heads = list(companions) if companions is not None else _companion_delegation_heads(registry=registry, heads=heads, now=now)
    values = []
    for head in heads:
        if head.get("family") != "delegation_lifecycle":
            continue
        try:
            value = _head_value(head, family="delegation_lifecycle", session_id=registry_session_id)
            edge_at = _wire_datetime(value.get("observed_at"), "observed_at")
        except (ValueError, TypeError, KeyError):
            continue
        if (
            value.get("run_id") != registry_run_id
            or value.get("provider") != registry_provider
            or value.get("authority_class") != "provider_runtime"
            or head.get("source_epoch") != registry_run_id
        ):
            continue
        values.append((edge_at, value))

    result = [dict(it) for it in items]
    if companion_heads:
        if registry_source == "claude_hook":
            existing_ids = {str(it.get("id") or "") for it in result}
            retired_ids = {
                str(it.get("id") or "") for it in (registry.get("recent_items") or []) if isinstance(it, Mapping) and it.get("id")
            }
            for _comp_at, is_fresh, comp_head, comp_value in companion_heads:
                if not is_fresh or comp_head.get("source") != "claude_console":
                    continue
                for comp_item in comp_value.get("items") or []:
                    if not isinstance(comp_item, Mapping):
                        continue
                    comp_id = str(comp_item.get("id") or "")
                    comp_kind = str(comp_item.get("kind") or "").strip().lower()
                    comp_status = str(comp_item.get("status") or "").strip().lower()
                    if (
                        not comp_id
                        or comp_id in existing_ids
                        or comp_id in retired_ids
                        or comp_kind in _AGENT_DELEGATION_KINDS
                        or comp_status in TERMINAL_DELEGATION_STATUSES
                    ):
                        continue
                    result.append(dict(comp_item))
                    existing_ids.add(comp_id)

        if result:
            companion_by_id: dict[str, Mapping[str, Any]] = {}
            for _comp_at, _fresh, _head, comp_value in companion_heads:
                for seq_key in ("items", "recent_items"):
                    for comp_item in comp_value.get(seq_key) or []:
                        if isinstance(comp_item, Mapping) and isinstance(comp_item.get("id"), str):
                            companion_by_id[comp_item["id"]] = comp_item
            for index, item in enumerate(result):
                comp = companion_by_id.get(str(item.get("id") or ""))
                if not comp:
                    continue
                result[index] = _enrich_item_from_companion(item, comp)

    for edge_at, value in sorted(values, key=lambda pair: pair[0]):
        edge = _mapping(value.get("item"))
        if edge.get("kind") not in _AGENT_DELEGATION_KINDS:
            continue
        tool_id = edge.get("parent_tool_call_id")
        matches = [
            index
            for index, item in enumerate(result)
            if item.get("kind") in (_AGENT_DELEGATION_KINDS | {"other"})
            and (
                (
                    item.get("id") == edge.get("id")
                    and (not tool_id or not item.get("parent_tool_call_id") or item.get("parent_tool_call_id") == tool_id)
                )
                or (item.get("kind") in _AGENT_DELEGATION_KINDS and tool_id and item.get("parent_tool_call_id") == tool_id)
            )
        ]
        if len(matches) != 1:
            continue
        index = matches[0]
        if value.get("operation") == "remove":
            if edge_at < observed_at:
                continue
            result.pop(index)
        elif value.get("operation") == "observe":
            registered_at = _optional_wire_datetime(result[index].get("registered_at"), "registered_at")
            if registered_at is not None and edge_at < registered_at:
                continue
            item = dict(result[index])
            if item.get("kind") == "other":
                item["kind"] = "subagent"
            if not item.get("description") and isinstance(edge.get("description"), str) and edge["description"].strip():
                item["description"] = edge["description"]
            if tool_id and (edge_at >= observed_at or not item.get("parent_tool_call_id")):
                item["parent_tool_call_id"] = tool_id
            if edge_at >= observed_at:
                item["status"] = edge["status"]
            for field in ("agent_type", "model", "is_fork", "parent_agent_id", "spawn_depth"):
                if edge.get(field) is not None and (edge_at >= observed_at or item.get(field) is None):
                    item[field] = edge[field]
            raw_progress = edge.get("native_progress")
            source_event = value.get("source_event")
            if isinstance(raw_progress, Mapping) or source_event == "PreToolUse":
                existing_progress = _mapping(item.get("native_progress"))
                existing_progress_at = _optional_wire_datetime(existing_progress.get("observed_at"), "native_progress.observed_at")
                if existing_progress_at is None or edge_at >= existing_progress_at:
                    merged_progress = dict(existing_progress)
                    if isinstance(raw_progress, Mapping):
                        merged_progress.update({k: v for k, v in raw_progress.items() if v is not None})
                        if not raw_progress.get("current_tool"):
                            merged_progress.pop("current_tool", None)
                    else:
                        merged_progress.pop("current_tool", None)
                    if (not isinstance(raw_progress, Mapping) or raw_progress.get("tool_count") is None) and source_event == "PreToolUse":
                        merged_progress["tool_count"] = int(existing_progress.get("tool_count") or 0) + 1
                    item["native_progress"] = merged_progress
                else:
                    merged_progress = dict(existing_progress)
                    changed = False
                    if isinstance(raw_progress, Mapping) and raw_progress.get("last_intent") and not merged_progress.get("last_intent"):
                        merged_progress["last_intent"] = raw_progress["last_intent"]
                        changed = True
                    if source_event == "PreToolUse" and merged_progress.get("tool_count") is None:
                        merged_progress["tool_count"] = 1
                        changed = True
                    if changed:
                        item["native_progress"] = merged_progress
            result[index] = item
    return result


def _project_delegation_task(item: Mapping[str, Any], children: Mapping[str, Any]) -> SessionDelegationTaskResponse:
    child = _mapping(
        children.get(item.get("parent_tool_call_id"))
        or children.get(f"native:{item.get('native_child_id')}")
        or children.get(f"native:{item.get('id')}")
    )
    progress_raw = dict(item["native_progress"]) if isinstance(item.get("native_progress"), Mapping) else None
    child_tokens = child.get("tokens")
    child_duration_ms = child.get("duration_ms")
    child_ctx_tokens = child.get("context_tokens")
    child_ctx_window = child.get("context_window")
    if (child_tokens is not None or child_duration_ms is not None or child_ctx_tokens is not None or child_ctx_window is not None) and (
        progress_raw is None
        or progress_raw.get("tokens") is None
        or progress_raw.get("duration_ms") is None
        or progress_raw.get("context_tokens") is None
        or progress_raw.get("context_window") is None
    ):
        enriched = dict(progress_raw or {})
        if enriched.get("tokens") is None and child_tokens is not None:
            enriched["tokens"] = int(child_tokens)
        if enriched.get("duration_ms") is None and child_duration_ms is not None:
            enriched["duration_ms"] = int(child_duration_ms)
        if enriched.get("context_tokens") is None and child_ctx_tokens is not None:
            enriched["context_tokens"] = int(child_ctx_tokens)
        if enriched.get("context_window") is None and child_ctx_window is not None:
            enriched["context_window"] = int(child_ctx_window)
        progress_raw = enriched
    is_fork_val = item.get("is_fork")
    if not isinstance(is_fork_val, bool):
        is_fork_val = child.get("is_fork") if isinstance(child.get("is_fork"), bool) else None
    spawn_depth_raw = item.get("spawn_depth") if item.get("spawn_depth") is not None else child.get("spawn_depth")
    spawn_depth_val = int(spawn_depth_raw) if isinstance(spawn_depth_raw, int) and not isinstance(spawn_depth_raw, bool) else None
    resolved_kind = "subagent" if item["kind"] == "other" and _text(child.get("session_id")) else item["kind"]
    return SessionDelegationTaskResponse(
        id=item["id"],
        kind=resolved_kind,
        status=item["status"],
        description=item.get("description") or _text(child.get("description")),
        agent_type=_text(item.get("agent_type")) or _text(child.get("agent_type")),
        model=_text(item.get("model")) or _text(child.get("model")),
        is_fork=is_fork_val,
        parent_agent_id=_text(item.get("parent_agent_id")) or _text(child.get("parent_agent_id")),
        spawn_depth=spawn_depth_val,
        first_observed_at=_optional_wire_datetime(item.get("first_observed_at"), "first_observed_at"),
        # A child session knows when it started; work with no session of its
        # own (a backgrounded command) carries the producer's start time.
        started_at=_optional_wire_datetime(child.get("started_at"), "started_at")
        or _optional_wire_datetime(item.get("started_at"), "started_at"),
        last_activity_at=_optional_wire_datetime(child.get("last_activity_at"), "last_activity_at"),
        session_id=_text(child.get("session_id")),
        user_messages=int(child["user_messages"]) if child.get("user_messages") is not None else None,
        assistant_messages=int(child["assistant_messages"]) if child.get("assistant_messages") is not None else None,
        tool_calls=int(child["tool_calls"]) if child.get("tool_calls") is not None else None,
        registered_at=_optional_wire_datetime(item.get("registered_at"), "registered_at"),
        last_live_observed_at=_optional_wire_datetime(item.get("last_live_observed_at"), "last_live_observed_at"),
        internal=item.get("internal") if isinstance(item.get("internal"), bool) else None,
        ended_at=_optional_wire_datetime(item.get("ended_at"), "ended_at"),
        native_progress=SessionDelegationProgress(**progress_raw) if progress_raw is not None else None,
    )


def _project_delegation(
    winner: tuple[Mapping[str, Any], dict[str, Any], datetime, datetime] | None,
    *,
    now: datetime,
    children: Mapping[str, Any],
    heads: Collection[Mapping[str, Any]] = (),
    lease_valid_until: datetime | None = None,
) -> SessionDelegationFacts:
    """Project the delegated-work axis, expired evidence included.

    An expired observation is not a claim that nothing is running - it is the
    absence of a claim. It keeps its timestamps so a client can render the age,
    but it never asserts `pending` or `none`.

    On a connected Helm session (a live control lease) the report outlives its
    own window only while an agent in it is still seen working: a subagent's
    tool hooks stamp its progress, and the next Stop brings a fresh registry.
    Otherwise nothing is reporting on the work (a command a finished subagent
    left behind, one that outlived every hook, a Shadow session, a Mac that
    went to sleep), so it is `unknown`, and the last report's items stay so
    every client can say what was last seen running and when.
    """
    if winner is None:
        return SessionDelegationFacts()
    head, value, observed_at, valid_until = winner
    source = str(head.get("source") or "").strip() or None
    lease_active = lease_valid_until is not None and lease_valid_until > now
    kinds: dict[str, int] = {}
    raw_kinds = value.get("kinds")
    if isinstance(raw_kinds, Mapping):
        for kind, count in raw_kinds.items():
            if isinstance(kind, str) and kind and type(count) is int and count > 0:
                kinds[kind] = count
    raw_count = value.get("count")
    count = raw_count if type(raw_count) is int and raw_count >= 0 else sum(kinds.values())
    companions = _companion_delegation_heads(registry=value, heads=heads, now=now) if heads else []
    raw_items = value.get("items")
    items = None
    if isinstance(raw_items, list):
        raw_items = _registry_items_with_lifecycle(
            raw_items,
            registry=value,
            observed_at=observed_at,
            heads=heads,
            now=now,
            companions=companions,
        )
        items = [_project_delegation_task(item, children) for item in raw_items]
        count = 0
        kinds = {}
        for item in items:
            if item.internal:
                continue
            count += 1
            kinds[item.kind] = kinds.get(item.kind, 0) + 1
    raw_recent = value.get("recent_items")
    if isinstance(raw_recent, list):
        enriched_recent = _enrich_recent_items_with_companions(
            [it for it in raw_recent if isinstance(it, Mapping)],
            companions=companions,
        )
        recent_items = [_project_delegation_task(item, children) for item in enriched_recent]
    else:
        recent_items = None
    if count == 0 and valid_until <= now:
        return SessionDelegationFacts(
            state="unknown",
            # Retain the last explicit empty registry for presentation only;
            # unknown still forbids treating it as a current no-work claim.
            items=[] if value.get("items") == [] else None,
            recent_items=recent_items,
            source=source,
            observed_at=observed_at,
            valid_until=valid_until,
        )
    held = valid_until <= now and lease_active and items is not None and _an_agent_is_seen_working(items, now=now)
    if valid_until <= now and not held:
        # The last report, served as unknown: what was seen, not what runs.
        return SessionDelegationFacts(
            state="unknown",
            count=count,
            kinds=kinds,
            items=items,
            recent_items=recent_items,
            source=source,
            observed_at=observed_at,
            valid_until=valid_until,
        )
    effective_valid_until = (
        max(valid_until, lease_valid_until) if count > 0 and lease_active and lease_valid_until is not None else valid_until
    )
    return SessionDelegationFacts(
        state="pending" if count > 0 else "none",
        count=count,
        kinds=kinds,
        items=items,
        recent_items=recent_items,
        blocks_parent=count > 0 and value.get("blocks_parent") is True,
        source=source,
        observed_at=observed_at,
        valid_until=effective_valid_until,
    )


#: How long an agent's own progress (a tool hook from inside it) vouches for
#: the registry it is in. The same window as one registry report
#: (catalogd's `_DELEGATION_DEFAULT_FRESHNESS_MS`).
_AGENT_PROGRESS_VOUCHES_FOR = timedelta(minutes=30)


_NOT_WORKING_STATUSES = PASSIVE_DELEGATION_STATUSES | TERMINAL_DELEGATION_STATUSES


def _an_agent_is_seen_working(items: Collection[SessionDelegationTaskResponse], *, now: datetime) -> bool:
    for item in items:
        if item.internal or item.kind not in _AGENT_DELEGATION_KINDS:
            continue
        statuses = {item.status, item.native_progress.status if item.native_progress is not None else None}
        if any((status or "").strip().lower() in _NOT_WORKING_STATUSES for status in statuses):
            continue
        progress_at = item.native_progress.observed_at if item.native_progress is not None else None
        if progress_at is not None and progress_at.tzinfo is None:
            progress_at = progress_at.replace(tzinfo=UTC)
        if progress_at is not None and now - progress_at < _AGENT_PROGRESS_VOUCHES_FOR:
            return True
    return False


def _with_transcript_background_tasks(
    delegation: SessionDelegationFacts,
    *,
    catalog_facts: Mapping[str, Any],
    control: SessionControlFacts,
    now: datetime,
) -> SessionDelegationFacts:
    """Background tasks the transcript shows still running, when no live registry speaks.

    Antigravity's hooks report no task registry: a turn can end while a
    command it started in the background (``task-N``) keeps running, and only
    the transcript records the start and the end. Claude's background Bash
    commands are recorded the same way. While the session's process
    is attached and nothing live claims the delegation axis, those open tasks
    are the background work. A live registry, empty or not, always wins.
    """
    if delegation.state in {"pending", "none"} or delegation.items == []:
        return delegation
    if control.connection not in {"connected", "degraded"}:
        return delegation
    facts = provider_facts_from_rows(catalog_facts.get("provider_facts"))
    facts.sort(key=lambda fact: (fact["at"], fact.get("source_position") or 0), reverse=True)
    open_tasks = BackgroundTasks.from_facts(facts).open_tasks()
    if not open_tasks:
        return delegation
    items = [
        SessionDelegationTaskResponse(
            id=task_id,
            kind=task_kind(start),
            status="running",
            description=_text(start.get("summary")) or _text(start.get("tool_name")),
            started_at=started_at,
        )
        for task_id, start, started_at in open_tasks
        # Timers are the schedules list's; Claude's async agents are child
        # sessions, which project below with their own live progress.
        if not is_timer(start) and not is_child_session(start)
    ]
    if not items:
        return delegation
    kinds: dict[str, int] = {}
    for item in items:
        kinds[item.kind] = kinds.get(item.kind, 0) + 1
    return SessionDelegationFacts(
        state="pending",
        count=len(items),
        kinds=kinds,
        items=items,
        recent_items=delegation.recent_items,
        source="transcript",
        observed_at=max((item.started_at for item in items if item.started_at is not None), default=now),
        valid_until=control.valid_until,
    )


def _with_active_child_sessions(
    delegation: SessionDelegationFacts,
    *,
    catalog_facts: Mapping[str, Any],
    now: datetime,
) -> SessionDelegationFacts:
    """Project live child subagent sessions onto delegation when no provider registry speaks.

    Providers without a native background-task registry (Codex, OpenCode, OMP,
    Antigravity) still maintain authoritative parent->child session rows with
    live activity heads or unfinished-transcript clocks. A live provider
    delegation registry, empty or not, always takes precedence.
    """
    if delegation.state in {"pending", "none"} or delegation.items == []:
        return delegation
    raw_children = catalog_facts.get("active_child_sessions")
    if not isinstance(raw_children, list) or not raw_children:
        return delegation

    items: list[SessionDelegationTaskResponse] = []
    observed_times: list[datetime] = []
    valid_untils: list[datetime] = []
    for child in raw_children:
        if not isinstance(child, Mapping):
            continue
        cid = _text(child.get("session_id"))
        live_status = _text(child.get("live_status"))
        if not cid or live_status not in {"running", "waiting"}:
            continue
        child_valid_until = _optional_wire_datetime(child.get("live_valid_until"), "live_valid_until")
        if child_valid_until is None or child_valid_until <= now:
            continue
        valid_untils.append(child_valid_until)
        child_observed = _optional_wire_datetime(child.get("live_observed_at"), "live_observed_at") or _optional_wire_datetime(
            child.get("last_activity_at"), "last_activity_at"
        )
        if child_observed is not None:
            observed_times.append(child_observed)

        progress_raw: dict[str, Any] = {"status": live_status}
        if child_observed is not None:
            progress_raw["observed_at"] = child_observed
        if _text(child.get("live_current_tool")):
            progress_raw["current_tool"] = _text(child.get("live_current_tool"))
        if _text(child.get("live_step_label")):
            progress_raw["step_label"] = _text(child.get("live_step_label"))
        for int_key in ("tokens", "context_tokens", "context_window", "duration_ms"):
            if type(child.get(int_key)) is int and int(child[int_key]) >= 0:
                progress_raw[int_key] = int(child[int_key])

        items.append(
            SessionDelegationTaskResponse(
                id=cid,
                kind="subagent",
                status=live_status,
                description=_text(child.get("description")) or _text(child.get("summary_title")),
                agent_type=_text(child.get("agent_type")),
                model=_text(child.get("model")),
                is_fork=child.get("is_fork") if isinstance(child.get("is_fork"), bool) else None,
                parent_agent_id=_text(child.get("parent_agent_id")),
                spawn_depth=child.get("spawn_depth") if type(child.get("spawn_depth")) is int else None,
                started_at=_optional_wire_datetime(child.get("started_at"), "started_at"),
                last_activity_at=_optional_wire_datetime(child.get("last_activity_at"), "last_activity_at"),
                session_id=cid,
                user_messages=int(child["user_messages"]) if child.get("user_messages") is not None else None,
                assistant_messages=int(child["assistant_messages"]) if child.get("assistant_messages") is not None else None,
                tool_calls=int(child["tool_calls"]) if child.get("tool_calls") is not None else None,
                native_progress=SessionDelegationProgress(**progress_raw),
            )
        )

    if not items or not valid_untils:
        return delegation
    return SessionDelegationFacts(
        state="pending",
        count=len(items),
        kinds={"subagent": len(items)},
        items=items,
        recent_items=delegation.recent_items,
        source="child_sessions",
        observed_at=max(observed_times, default=now),
        valid_until=max(valid_untils),
    )


def _project_control(
    winner: tuple[Mapping[str, Any], dict[str, Any], datetime, datetime] | None,
    *,
    supported_operations: set[str],
) -> SessionControlFacts | None:
    if winner is None:
        return None
    head, value, observed_at, valid_until = winner
    raw_state = value.get("state")
    connection = {
        "attached": "connected",
        "degraded": "degraded",
        "detached": "disconnected",
    }.get(raw_state, "unknown")
    grants = set(_validated_grants(value))

    def action(name: str) -> SessionActionAvailability:
        operation = _ACTION_OPERATION[name]
        if operation not in supported_operations:
            return SessionActionAvailability(state="unavailable", reason="unsupported")
        if operation not in grants:
            return SessionActionAvailability(state="unavailable", reason="not_granted")
        if connection != "connected":
            return SessionActionAvailability(state="unavailable", reason="connection_unavailable")
        return SessionActionAvailability(state="available")

    raw_terminal_attached = value.get("terminal_attached")
    return SessionControlFacts(
        ownership="owned",
        connection=connection,
        connection_id=str(value.get("connection_id") or "").strip() or None,
        lease_generation=str(value.get("lease_generation") or "").strip() or None,
        control_plane=None,
        # Carry the observation through verbatim. Absent stays absent: a
        # provider that cannot see attachment must not be reported as having
        # observed nothing attached.
        terminal_attached=raw_terminal_attached if isinstance(raw_terminal_attached, bool) else None,
        observed_at=observed_at,
        valid_until=valid_until,
        actions=SessionControlActions(
            send_input=action("send_input"),
            interrupt=action("interrupt"),
            terminate=action("terminate"),
            reattach=SessionActionAvailability(state="unavailable", reason="unsupported"),
            resume=action("resume"),
        ),
    )


def _control_run_id(
    winner: tuple[Mapping[str, Any], dict[str, Any], datetime, datetime] | None,
) -> str | None:
    if winner is None:
        return None
    return _text(winner[1].get("run_id"))


def _head_diagnostic(
    family: Literal["activity", "delegation", "control"],
    winner: tuple[Mapping[str, Any], dict[str, Any], datetime, datetime] | None,
) -> FactHeadDiagnostic | None:
    if winner is None:
        return None
    head, _value, observed_at, valid_until = winner
    updated_commit_seq = head.get("updated_commit_seq")
    return FactHeadDiagnostic(
        family=family,
        subject_key=str(head.get("subject_key") or ""),
        source=str(head.get("source") or ""),
        source_epoch=str(head.get("source_epoch") or ""),
        evidence_hash=str(head.get("evidence_hash") or ""),
        observed_at=observed_at,
        valid_until=valid_until,
        updated_commit_seq=updated_commit_seq if isinstance(updated_commit_seq, int) else None,
    )


def _valid_until(
    family: str,
    *,
    head: Mapping[str, Any],
    value: Mapping[str, Any],
    observed_at: datetime,
    asserted_at: datetime | None = None,
) -> datetime:
    if family == "control":
        ttl_ms = value.get("lease_ttl_ms")
        if type(ttl_ms) is not int or ttl_ms <= 0:
            raise ValueError("control lease_ttl_ms must be positive")
        anchor = max(observed_at, asserted_at) if asserted_at is not None else observed_at
        return anchor + timedelta(milliseconds=ttl_ms)
    raw = value.get("valid_until") or head.get("valid_until")
    declared = _wire_datetime(raw, "valid_until")
    if family != "activity":
        return declared
    # One lease, and nothing else. The producer's per-phase window used to be a
    # floor here: `thinking` was declared current for 90s and `blocked` for a
    # day, and neither was a statement about transport — they were guesses about
    # how long a phase ought to last, which is how a session headlined "Blocked"
    # long after the dialog closed. A phase that genuinely lasts is kept current
    # by the machine asserting it, not by a window that outlives the evidence.
    return _activity_lease_until(head, observed_at, asserted_at) or observed_at


# Activity used to expire purely on producer time: a `thinking` observation was
# current for 90s from when it was *observed*, so transit delay ate the budget.
# On 2026-09-17 a delivery backlog made every OMP session's activity arrive
# already expired, and sessions that were alive and working left Live now.
#
# The lease is anchored to evidence that the session is *still* being reported.
# Two things can be that: the host receiving an observation, and the Machine
# Agent asserting a status it is not restating. The second is what a hook
# provider needs — it says nothing between its own events, so a ten-minute tool
# call would otherwise age out of freshness while the session demonstrably runs.
#
# It stays replay-safe. An observation re-delivered is a duplicate, never
# becomes the head, and so cannot renew anything; an assertion carries the time
# it was minted and only a strictly newer one is accepted, so replaying an old
# frame renews nothing either.
ACTIVITY_OBSERVATION_LEASE = timedelta(seconds=15)
MAX_OBSERVATION_DELAY = timedelta(seconds=60)


def _activity_lease_until(
    head: Mapping[str, Any],
    observed_at: datetime,
    asserted_at: datetime | None = None,
) -> datetime | None:
    # A receipt it cannot read is not an error: it means no lease from that
    # anchor. Raising here would reject the whole head and serve the session as
    # `unknown` — the exact failure this code exists to prevent. SQLite hands
    # back naive datetimes, which is the ordinary case, not a malformed one.
    anchors: list[datetime] = []
    received_at = _head_receipt(head)
    if received_at is not None and received_at - observed_at <= MAX_OBSERVATION_DELAY:
        # An observation delivered long after it was made gets no lease of its
        # own, so a drained backlog cannot make a finished session look busy.
        anchors.append(received_at)
    if asserted_at is not None:
        # Not subject to that delay: an assertion is a *current* statement by a
        # live machine about a phase it is not claiming to have just observed.
        anchors.append(asserted_at)
    if not anchors:
        return None
    return max(anchors) + ACTIVITY_OBSERVATION_LEASE


def _head_receipt(head: Mapping[str, Any]) -> datetime | None:
    raw = head.get("received_at")
    if raw is None or raw == "":
        return None
    try:
        received_at = raw if isinstance(raw, datetime) else datetime.fromisoformat(str(raw).replace("Z", "+00:00"))
    except ValueError:
        return None
    if received_at.tzinfo is None:
        received_at = received_at.replace(tzinfo=UTC)
    return received_at


def _head_value(
    head: Mapping[str, Any],
    *,
    family: Literal["activity", "delegation", "delegation_lifecycle", "control", "continuation"],
    session_id: str,
) -> dict[str, Any]:
    raw_value = head.get("value")
    if isinstance(raw_value, Mapping):
        value: Any = dict(raw_value)
    else:
        raw = head.get("value_json")
        value = json.loads(raw) if isinstance(raw, str) else raw
    if not isinstance(value, dict):
        raise ValueError("fact head value must contain an object")
    if head.get("session_id") != session_id:
        raise ValueError("fact head indexed session_id does not match the requested session")
    if value.get("session_id") != session_id:
        raise ValueError("fact head session_id does not match its value")
    source = head.get("source")
    if not isinstance(source, str) or not source.strip() or value.get("source") != source:
        raise ValueError("fact head source does not match its value")
    # Ingest verifies every identity's hash against its canonical content
    # (`validate_machine_evidence_identities`) and catalogd computes the hash
    # itself for every fact it writes, so a stored activity or delegation head's
    # hash cannot disagree with its value. Recomputing it on every read cost a
    # canonical JSON dump and a SHA-256 per head: ~3.6 ms for one busy Console
    # session, ~140 ms for a 40-row timeline page of them. Control heads keep the
    # check: they grant authority (`authorize_exact_control_fact`), are few per
    # session, and are the one place a forged head would be worth something.
    if family == "control" and canonical_evidence_hash(value) != head.get("evidence_hash"):
        raise ValueError("fact head evidence_hash does not match its value")
    if family in {"activity", "delegation"}:
        run_id = str(value.get("run_id") or "").strip()
        if not run_id:
            raise ValueError(f"{family} run_id is missing")
        expected_subject = f"run:{run_id}"
    elif family == "delegation_lifecycle":
        run_id = str(value.get("run_id") or "").strip()
        agent_id = _text(_mapping(value.get("item")).get("id"))
        if not run_id or not agent_id:
            raise ValueError("delegation lifecycle identity is missing")
        expected_subject = f"run:{run_id}:agent:{agent_id}"
    elif family == "control":
        connection_id = str(value.get("connection_id") or "").strip()
        lease_generation = str(value.get("lease_generation") or "").strip()
        if not connection_id or not lease_generation:
            raise ValueError("control connection identity is missing")
        expected_subject = f"connection:{connection_id}:{lease_generation}"
        _validated_grants(value)
    else:
        expected_subject = f"resume:{session_id}"
        if value.get("contract_state") not in {"valid", "invalid"}:
            raise ValueError("continuation contract_state is invalid")
    if head.get("subject_key") != expected_subject:
        raise ValueError("fact head subject_key does not match its value")
    return value


def _validated_grants(value: Mapping[str, Any]) -> list[str]:
    raw_grants = value.get("granted_operations")
    if not isinstance(raw_grants, list) or any(not isinstance(operation, str) for operation in raw_grants):
        raise ValueError("control granted_operations must be a string list")
    if raw_grants != sorted(set(raw_grants)) or any(operation not in _GRANTED_OPERATIONS for operation in raw_grants):
        raise ValueError("control granted_operations must be sorted, unique, and supported")
    return raw_grants


def _wire_datetime(value: Any, field: str) -> datetime:
    if isinstance(value, datetime):
        return _aware(value, field)
    if not isinstance(value, str):
        raise ValueError(f"{field} must be an RFC3339 timestamp")
    try:
        return _aware(datetime.fromisoformat(value.replace("Z", "+00:00")), field)
    except ValueError as exc:
        raise ValueError(f"{field} must be an RFC3339 timestamp") from exc


def _optional_wire_datetime(value: Any, field: str) -> datetime | None:
    if value is None or value == "":
        return None
    return _wire_datetime(value, field)


def _aware(value: datetime, field: str) -> datetime:
    if value.tzinfo is None:
        raise ValueError(f"{field} must include a timezone")
    return value.astimezone(UTC)


__all__ = [
    "ControlFactAuthorization",
    "FactHeadDiagnostic",
    "ShadowSessionStateProjection",
    "authorize_exact_control_fact",
    "project_served_session_state_facts",
    "project_shadow_session_state_facts",
]
