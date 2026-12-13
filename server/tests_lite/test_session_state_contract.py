from __future__ import annotations

import dataclasses
import json
import os
from dataclasses import replace
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.machine_evidence import canonical_evidence_hash
from zerg.provider_contract.managed_provider_contracts import managed_provider_names
from zerg.services.agents.kernel_capabilities import KernelSessionCapabilities
from zerg.services.console_control_projection import project_console_control
from zerg.services.session_liveness_facts import ActivityObservation
from zerg.services.session_liveness_facts import ControlObservation
from zerg.services.session_liveness_facts import HostObservation
from zerg.services.session_liveness_facts import LifecycleFact
from zerg.services.session_liveness_facts import PhaseObservation
from zerg.services.session_liveness_facts import ProcessObservation
from zerg.services.session_liveness_facts import SessionLivenessFacts
from zerg.services.session_runtime import SessionRuntimeView
from zerg.services.session_state_contract import SessionDelegationFacts
from zerg.services.session_state_contract import SessionDelegationTaskResponse
from zerg.services.session_state_contract import SessionHostFacts
from zerg.services.session_state_contract import build_archive_session_state_facts
from zerg.services.session_state_contract import build_session_state_facts
from zerg.services.session_state_contract import project_transcript_facts
from zerg.services.session_state_facts_projector import project_served_session_state_facts
from zerg.services.session_views import build_compat_runtime_display_response

NOW = datetime(2026, 7, 11, 18, 0, tzinfo=timezone.utc)


def _session(**overrides):
    values = {
        "started_at": NOW - timedelta(hours=1),
        "ended_at": None,
        "launch_surface": None,
        "transcript_revision": 3,
    }
    values.update(overrides)
    return SimpleNamespace(**values)


def _runtime(
    *,
    phase: str | None,
    confidence: str | None = "live",
    terminal_state: str | None = None,
    terminal_reason: str | None = None,
    tool: str | None = None,
    source: str = "codex_bridge",
):
    observed_at = NOW - timedelta(seconds=5) if phase is not None else None
    return SessionRuntimeView(
        signal_tier="phase_signal" if phase is not None else "none",
        runtime_phase=phase,
        phase_started_at=observed_at,
        last_progress_at=observed_at,
        runtime_source=source,
        terminal_state=terminal_state,
        terminal_reason=terminal_reason or terminal_state,
        terminal_source=source if terminal_state else None,
        runtime_version=1,
        status="idle",
        presence_state=phase,
        presence_tool=tool,
        presence_updated_at=observed_at,
        last_live_at=observed_at,
        display_phase="legacy copy must not matter",
        active_tool=tool,
        confidence=confidence,
        timeline_anchor_at=NOW,
        freshness_expires_at=NOW + timedelta(minutes=5) if confidence == "live" else NOW - timedelta(seconds=1),
    )


def _capabilities(
    *,
    label: str = "live",
    live: bool = True,
    reattach: bool = True,
    observe: bool = False,
    search: bool = False,
    run_id: str | None = "00000000-0000-0000-0000-000000000002",
):
    return KernelSessionCapabilities(
        session_id="00000000-0000-0000-0000-000000000001",
        thread_id="00000000-0000-0000-0000-000000000003",
        run_id=run_id,
        connection_id=7 if live or reattach else None,
        control_plane="codex_bridge" if live or reattach else None,
        connection_state="attached" if live else "detached" if reattach else None,
        control_label=label,
        live_control_available=live,
        host_reattach_available=reattach,
        observe_only=observe,
        search_only=search,
        can_send_input=live,
        can_interrupt=live,
        can_terminate=live,
        can_tail_output=live or observe,
        can_resume=live or reattach,
        staleness_reason=None if live else "connection_released" if reattach else "imported_only",
        lease_generation=f"7:{(NOW - timedelta(minutes=1)).isoformat()}" if live or reattach else None,
    )


def _liveness(*, managed: bool = True, expires_at: datetime | None = None, process: str = "unknown"):
    expires_at = expires_at if expires_at is not None else NOW + timedelta(minutes=5)
    return SessionLivenessFacts(
        control_path="managed" if managed else "unmanaged",
        control=ControlObservation(
            state="online" if managed else "none",
            source="machine_heartbeat" if managed else None,
            last_seen_at=NOW - timedelta(seconds=5) if managed else None,
            expires_at=expires_at if managed else None,
        ),
        process_state="running" if process == "observed" else "unknown",
        host=HostObservation(state="online", last_seen_at=NOW - timedelta(seconds=5), source="machine_heartbeat"),
        process=ProcessObservation(status=process, source="machine_process_scan"),
        phase=PhaseObservation(kind=None, tool=None, source=None, observed_at=None, expires_at=None),
        activity=ActivityObservation(last_transcript_at=NOW, last_runtime_signal_at=NOW, last_progress_at=NOW),
        lifecycle=LifecycleFact(state="open"),
    )


def _facts(*, runtime=None, capabilities=None, liveness=None, session=None, **kwargs):
    params = {
        "last_activity_at": NOW - timedelta(seconds=10),
        "user_messages": 2,
        "assistant_messages": 2,
        "now": NOW,
    }
    params.update(kwargs)
    return build_session_state_facts(
        session=session or _session(),
        runtime_view=runtime,
        capabilities=capabilities or _capabilities(),
        liveness=liveness or _liveness(),
        **params,
    )


def test_expired_activity_with_live_control_is_unknown_plus_live_control():
    facts = _facts(runtime=_runtime(phase="blocked", confidence="stale", tool="Bash"))

    assert facts.activity.state == "unknown"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "no_recent_activity"
    assert facts.presentation.primary.label == "Last observed blocked"
    assert facts.presentation.access is not None
    assert facts.presentation.access.label == "Live control"
    assert "Ready" not in facts.model_dump_json()


def test_stale_observation_label_names_what_was_seen_and_carries_its_clock():
    """The label must not assert a current state, and must not leak a raw enum.

    "No recent activity (last: idle)" said nothing a reader could act on: `last`
    was the activity *kind*, not a time, so a quiet session read as broken. The
    label names the observation; `observed_at` lets every client render its age.

    Uses a raw kind outside the Helm idle-persistence set (see
    `test_helm_idle_with_a_live_control_lease_stays_plain_idle` below) so this
    stays a test of the last-seen label itself, not of when it fires.
    """

    facts = _facts(runtime=_runtime(phase="blocked", confidence="stale", tool="Bash"))

    primary = facts.presentation.primary
    assert primary is not None
    assert primary.key == "no_recent_activity"
    assert primary.label == "Last observed blocked"
    assert primary.tone == "quiet"
    # The clock the clients render from.
    assert primary.observed_at is not None
    assert primary.observed_at == facts.activity.observed_at
    # No claim of a current state, and no raw kind in the prose.
    assert "(last:" not in primary.label
    assert facts.activity.state == "unknown"
    assert facts.activity.raw_kind == "blocked"


@pytest.mark.parametrize("phase", ["idle", "needs_user"])
def test_helm_idle_with_a_live_control_lease_stays_plain_idle(phase):
    """David's 2026-09 product decision: a managed Helm session sees every turn
    start through hooks/channel, so a still-fresh control lease is itself the
    evidence nothing changed since the last idle/needs_user observation. It
    must not decay into "Last observed idle" the way a stale thinking/running
    observation legitimately does (see
    `test_expired_activity_with_live_control_is_unknown_plus_live_control`) --
    only the liveness evidence itself going stale should demote it, which
    `test_last_observed_idle_when_the_control_lease_has_gone_stale` covers.
    """

    facts = _facts(runtime=_runtime(phase=phase, confidence="stale"))

    assert facts.mode == "helm"
    assert facts.control.connection == "connected"
    assert facts.activity.state == "unknown"
    assert facts.activity.raw_kind == phase
    primary = facts.presentation.primary
    assert primary is not None
    assert primary.key == "idle"
    assert primary.label == "Idle"
    assert primary.tone == "idle"
    assert primary.observed_at == facts.activity.observed_at


def test_activity_unknown_when_the_control_lease_has_gone_stale():
    """A lost lease (reattach-only, not currently live) is a real liveness gap,
    unlike an ordinary idle/needs_user activity window expiring on its own --
    Longhouse cannot vouch that nothing changed while the lease was down. This
    never reached "Idle" nor even "Last observed idle" before this change
    either: a disconnected control path already fell all the way to the
    generic "Activity unknown", which the idle-persistence override must not
    disturb.
    """

    facts = _facts(
        runtime=_runtime(phase="idle", confidence="stale"),
        capabilities=_capabilities(live=False, reattach=True),
    )

    assert facts.mode == "helm"
    assert facts.control.connection == "disconnected"
    primary = facts.presentation.primary
    assert primary is not None
    assert primary.key == "activity_unknown"
    assert primary.label == "Activity unknown"


def test_shadow_idle_does_not_borrow_the_helm_idle_override():
    """`observe_only` sessions are Shadow regardless of what the control axis
    reports (see `_mode`), and Shadow never sees every turn start the way a
    managed Helm session does. The override is scoped to `mode == "helm"`
    specifically so a Shadow row can never read plain "Idle" off a control path
    it does not own the way Helm does -- even in the unusual case where a
    Shadow session's control facts still resolve to a live connection.
    """

    facts = _facts(
        runtime=_runtime(phase="idle", confidence="stale"),
        capabilities=_capabilities(observe=True, live=True, reattach=True),
    )

    assert facts.mode == "shadow"
    assert facts.control.connection == "connected"
    primary = facts.presentation.primary
    assert primary is not None
    assert primary.key == "no_recent_activity"
    assert primary.label == "Last observed idle"


def test_console_idle_does_not_borrow_the_helm_idle_override():
    """Console has its own turn lifecycle (a durable turn row), not per-turn
    hooks/channel evidence, so it must not borrow the Helm idle-persistence
    override even on the rare row whose activity axis carries a raw idle kind.
    """

    facts = _facts(
        runtime=_runtime(phase="idle", confidence="stale"),
        session=_session(origin_kind="console"),
        capabilities=replace(
            _capabilities(label="live", live=False, reattach=False),
            control_owned=True,
        ),
        execution_lifetime="one_shot",
    )

    assert facts.mode == "console"
    primary = facts.presentation.primary
    assert primary is not None
    assert primary.key == "no_recent_activity"
    assert primary.label == "Last observed idle"


def test_mode_does_not_consume_the_rolled_up_control_label():
    live = _facts(
        runtime=None,
        capabilities=_capabilities(label="deliberately-wrong-label", live=True, reattach=False),
    )
    reattachable = _facts(
        runtime=None,
        capabilities=_capabilities(label="imported", live=False, reattach=True),
    )
    shadow = _facts(
        runtime=None,
        capabilities=_capabilities(label="live", live=False, reattach=False, observe=True, run_id=None),
        liveness=_liveness(managed=False),
    )
    console = _facts(
        runtime=None,
        session=_session(origin_kind="console"),
        capabilities=replace(
            _capabilities(label="live", live=False, reattach=False),
            control_owned=True,
        ),
        execution_lifetime="one_shot",
    )

    assert live.mode == "helm"
    assert reattachable.mode == "helm"
    assert shadow.mode == "shadow"
    assert console.mode == "console"


def test_idle_and_ordinary_needs_user_normalize_to_quiescent_idle():
    for phase in ("idle", "needs_user"):
        facts = _facts(runtime=_runtime(phase=phase))
        assert facts.activity.state == "quiescent"
        assert facts.activity.raw_kind == phase
        assert facts.presentation.primary is not None
        assert facts.presentation.primary.label == "Idle"
        assert facts.pending_interaction is None


def test_pending_question_outranks_quiescent_without_mutating_activity():
    facts = _facts(
        runtime=_runtime(phase="needs_user"),
        pause_request={
            "id": "pause-1",
            "kind": "structured_question",
            "status": "pending",
            "occurred_at": NOW - timedelta(seconds=4),
            "can_respond": True,
        },
    )

    assert facts.activity.state == "quiescent"
    assert facts.pending_interaction is not None
    assert facts.pending_interaction.kind == "question"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Needs your answer"


#: A primary whose whole meaning is "the user owes something".
ATTENTION_PRIMARY_KEYS = ("blocked", "needs_answer", "needs_approval")


@pytest.mark.parametrize("phase", ["idle", "needs_user", "blocked", "stalled", "thinking", "running"])
def test_no_activity_phase_alone_claims_the_user_owes_something(phase):
    """The 2026-09-18 regression, as a table over every provider phase.

    A Claude Helm session read "Blocked" beside a timeline that already said its
    question had been answered in the terminal. Nothing was stuck: the badge was
    rendering an activity observation, which carries no key, as a claim about
    *the user*. Either axis may describe what the provider is doing. Only the
    interaction axis may say the user owes something, so every phase is checked
    in the exact shape that produced the defect — no pending interaction.
    """

    facts = _facts(runtime=_runtime(phase=phase))

    assert facts.pending_interaction is None
    primary = facts.presentation.primary
    assert primary is not None, phase
    assert primary.key not in ATTENTION_PRIMARY_KEYS, (phase, primary)
    assert primary.tone != "blocked", (phase, primary)


def test_a_keyed_interaction_is_still_what_makes_a_wait_visible():
    """The other half of the invariant: deleting the fiction must not lose the fact.

    The defect was never that Longhouse showed a wait. It was that it invented
    one with no owner. A held question has an owner, so it still reads — and it
    says which kind of wait it is rather than one generic sentence.
    """

    for kind, key, label in (
        ("structured_question", "needs_answer", "Needs your answer"),
        ("permission_prompt", "needs_approval", "Needs approval"),
        ("plan_approval", "needs_approval", "Needs approval"),
    ):
        facts = _facts(
            runtime=_runtime(phase="blocked"),
            pause_request={
                "id": f"pause-{kind}",
                "kind": kind,
                "status": "pending",
                "occurred_at": NOW - timedelta(seconds=4),
                "can_respond": True,
            },
        )

        assert facts.has_answerable_pending_interaction is True, kind
        display = build_compat_runtime_display_response(
            session_state=facts,
            pause_request=None,
            now=NOW,
        )
        assert display.needs_attention is True, kind

        primary = facts.presentation.primary
        assert primary is not None, kind
        assert primary.key == key, kind
        assert primary.label == label, kind


@pytest.mark.parametrize(
    ("can_respond", "expected_key", "expected_label"),
    [(False, "ended", "Run failed"), (True, "needs_answer", "Needs your answer")],
)
def test_failed_run_yields_to_interaction_only_when_it_can_be_answered(can_respond, expected_key, expected_label):
    facts = _facts(
        runtime=_runtime(phase=None, confidence="stale", terminal_state="run_failed"),
        pause_request={
            "id": "pause-terminal",
            "kind": "structured_question",
            "status": "pending",
            "occurred_at": NOW - timedelta(seconds=4),
            "can_respond": can_respond,
        },
        session=_session(ended_at=NOW - timedelta(seconds=2)),
    )

    assert facts.pending_interaction is not None
    assert facts.pending_interaction.can_respond is can_respond
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == expected_key
    assert facts.presentation.primary.label == expected_label


@pytest.mark.parametrize(
    ("phase", "expected_key", "expected_label"),
    [("thinking", "thinking", "Thinking"), ("running", "executing", "Running a command")],
)
def test_current_activity_outlives_failed_run(phase, expected_key, expected_label):
    facts = _facts(
        runtime=_runtime(phase=phase, confidence="live", terminal_state="run_failed", tool="Bash"),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
    )

    assert facts.run is not None and facts.run.lifecycle == "ended"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == expected_key
    assert facts.presentation.primary.label == expected_label


def test_live_delegation_outlives_failed_parent_run():
    delegation = SessionDelegationFacts(
        state="pending",
        count=1,
        kinds={"subagent": 1},
        observed_at=NOW - timedelta(seconds=5),
        valid_until=NOW + timedelta(minutes=5),
    )
    facts = _facts(
        runtime=_runtime(phase="idle", confidence="live", terminal_state="run_failed"),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
        delegation=delegation,
    )

    assert facts.run is not None and facts.run.lifecycle == "ended"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "delegated_work"
    assert facts.presentation.primary.label == "1 agent still running"


@pytest.mark.parametrize(
    ("blocks_parent", "expected_key", "expected_label"),
    [
        # An open Antigravity prompt whose model went quiet to wait on its
        # workers says so; that is not thinking.
        (True, "delegated_work", "Waiting on 3 agents"),
        # Work merely running beside a busy loop (a Claude background agent)
        # never outranks the loop's own thinking; it rides along in the label.
        (False, "thinking", "Thinking · 3 agents"),
    ],
)
def test_a_loop_blocked_on_its_workers_reads_as_waiting_not_thinking(blocks_parent, expected_key, expected_label):
    delegation = SessionDelegationFacts(
        state="pending",
        count=3,
        kinds={"subagent": 3},
        blocks_parent=blocks_parent,
        observed_at=NOW - timedelta(seconds=5),
        valid_until=NOW + timedelta(minutes=2),
    )
    facts = _facts(runtime=_runtime(phase="thinking"), delegation=delegation)

    assert facts.activity.state == "thinking"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == expected_key
    assert facts.presentation.primary.label == expected_label
    assert facts.presentation.signal is not None and facts.presentation.signal.state == "working"


def test_acp_keepalive_with_only_transcript_commands_does_not_claim_inference():
    delegation = SessionDelegationFacts(
        state="pending", count=2, kinds={"shell": 2}, source="transcript", observed_at=NOW - timedelta(minutes=40)
    )
    facts = _facts(runtime=_runtime(phase="thinking", source="antigravity_acp"), delegation=delegation)
    assert facts.presentation.primary.label == "Turn open · 2 commands"
    assert facts.presentation.primary.main_label == "Turn open"


def test_main_label_names_the_loop_alone_when_background_work_rides_along():
    """A surface that shows background work on its own line reads the loop's state without the count."""

    delegation = SessionDelegationFacts(
        state="pending",
        count=3,
        kinds={"subagent": 3},
        observed_at=NOW - timedelta(seconds=5),
        valid_until=NOW + timedelta(minutes=2),
    )
    busy = _facts(runtime=_runtime(phase="thinking"), delegation=delegation)
    assert busy.presentation.primary is not None
    assert busy.presentation.primary.label == "Thinking · 3 agents"
    assert busy.presentation.primary.main_label == "Thinking"

    alone = _facts(runtime=_runtime(phase="thinking"))
    assert alone.presentation.primary is not None
    assert alone.presentation.primary.label == "Thinking"
    assert alone.presentation.primary.main_label is None


def test_unanswerable_interaction_does_not_claim_a_wait():
    facts = _facts(
        runtime=_runtime(phase="idle"),
        pause_request={
            "id": "pause-local-only",
            "kind": "structured_question",
            "status": "pending",
            "occurred_at": NOW - timedelta(seconds=4),
        },
    )

    assert facts.pending_interaction is not None
    assert facts.pending_interaction.can_respond is False
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "idle"

    assert facts.has_answerable_pending_interaction is False
    display = build_compat_runtime_display_response(
        session_state=facts,
        pause_request=None,
        now=NOW,
    )
    assert display.needs_attention is False


def test_transcript_lag_never_becomes_provider_working():
    facts = _facts(
        runtime=_runtime(phase="idle"),
        has_pending_response_turn=True,
        user_messages=3,
        assistant_messages=2,
    )

    assert facts.activity.state == "quiescent"
    assert facts.transcript.convergence == "lagging"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Idle"
    assert facts.presentation.transcript is not None
    assert facts.presentation.transcript.label == "Transcript catching up"
    assert "Working" not in facts.model_dump_json()


def test_current_render_supersedes_unanswered_message_heuristic():
    facts = project_transcript_facts(
        session=_session(),
        last_activity_at=NOW,
        user_messages=3,
        assistant_messages=2,
        archive_state="current",
        source_revision=11,
        durable_revision=17,
        render_revision=13,
        transcript_last_append_at=NOW - timedelta(seconds=3),
    )

    assert facts.convergence == "current"


def test_current_archive_ignores_later_session_row_revision():
    facts = project_transcript_facts(
        session=_session(),
        last_activity_at=NOW,
        has_visible_transcript_preview=True,
        user_messages=1,
        assistant_messages=1,
        archive_state="current",
        source_revision=100,
        durable_revision=190,
        render_revision=181,
    )

    assert facts.convergence == "current"


def test_current_archive_lags_when_source_is_newer_than_render():
    facts = project_transcript_facts(
        session=_session(),
        last_activity_at=NOW,
        has_visible_transcript_preview=True,
        user_messages=1,
        assistant_messages=1,
        archive_state="current",
        source_revision=200,
        durable_revision=200,
        render_revision=181,
    )

    assert facts.convergence == "lagging"


@pytest.mark.parametrize(
    "end_reason",
    ["failed", "provider_launch_failed", "cancelled", None],
    ids=["failed", "provider_launch_failed", "cancelled", "running"],
)
@pytest.mark.parametrize(
    ("render_revision", "expected_convergence"),
    [(3543003, "current"), (3543002, "lagging")],
    ids=["covered", "missing_content"],
)
def test_no_reply_turn_convergence_is_independent_of_run_outcome(end_reason, render_revision, expected_convergence):
    transcript = project_transcript_facts(
        session=_session(origin_kind="console"),
        last_activity_at=NOW,
        user_messages=1,
        assistant_messages=0,
        archive_state="current",
        source_revision=3543003,
        durable_revision=3543003,
        render_revision=render_revision,
    )
    facts = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=3543144,
        catalog_facts={
            "catalog": {"origin_kind": "console", "provider": "cursor"},
            "latest_run": {
                "id": "run-1",
                "started_at": NOW - timedelta(minutes=1),
                "ended_at": NOW if end_reason is not None else None,
                "exit_status": end_reason,
            },
        },
        heads=(),
        supported_operations=(),
        pending_interaction=None,
        transcript=transcript,
        host=SessionHostFacts(state="unknown"),
        now=NOW,
    )

    assert facts.run is not None
    # An unterminated Console run with no in-flight turn is not "running": Console
    # ownership is its turn state, and an expired/absent turn is an unknown
    # outcome, never a run end. The convergence assertions below are the subject
    # of this test and are independent of that axis.
    assert facts.run.lifecycle == ("ended" if end_reason is not None else "unknown")
    assert facts.run.end_reason == end_reason
    assert facts.activity.state == "unknown"
    assert facts.transcript.convergence == expected_convergence
    assert (facts.presentation.transcript is not None) == (expected_convergence == "lagging")
    if end_reason is not None:
        assert facts.presentation.primary is not None
        expected_key = "idle" if end_reason == "cancelled" else "ended"
        assert facts.presentation.primary.key == expected_key
        assert (facts.presentation.primary.tone == "blocked") == (end_reason in {"failed", "provider_launch_failed"})


def _delegation_head(
    *,
    session_id: str,
    run_id: str,
    count: int,
    kinds: dict[str, int],
    observed_at: datetime,
    valid_until: datetime,
    source: str = "claude_hook",
):
    """One delegation reducer head, shaped exactly as the writer emits it."""
    value = {
        "authority_class": "provider_runtime",
        "provider": "claude",
        "session_id": session_id,
        "run_id": run_id,
        "count": count,
        "kinds": kinds,
        "source": source,
        "observed_at": observed_at.isoformat(),
        "valid_until": valid_until.isoformat(),
    }
    return {
        "family": "delegation",
        "subject_key": f"run:{run_id}",
        "source": source,
        "source_epoch": run_id,
        "session_id": session_id,
        "evidence_hash": canonical_evidence_hash(value),
        "value_json": json.dumps(value),
        "valid_until": valid_until,
    }


def _served_with_delegation(heads, *, now=NOW):
    return project_served_session_state_facts(
        session_id="session-1",
        commit_seq=7,
        catalog_facts={
            "catalog": {"provider": "claude"},
            "latest_run": {"id": "run-1", "started_at": NOW - timedelta(minutes=5), "ended_at": None},
        },
        heads=heads,
        supported_operations=(),
        pending_interaction=None,
        transcript=project_transcript_facts(
            session=_session(),
            last_activity_at=NOW,
            user_messages=1,
            assistant_messages=1,
            archive_state="current",
            source_revision=3,
            durable_revision=3,
            render_revision=3,
        ),
        host=SessionHostFacts(state="unknown"),
        now=now,
    )


def test_pending_delegation_speaks_for_a_session_whose_own_loop_is_idle():
    # The whole point of the axis: the main loop is done, something it started
    # is not. Before this the session read "Idle" while a background agent ran.
    facts = _served_with_delegation(
        (
            _delegation_head(
                session_id="session-1",
                run_id="run-1",
                count=1,
                kinds={"subagent": 1},
                observed_at=NOW - timedelta(minutes=1),
                valid_until=NOW + timedelta(minutes=29),
            ),
        )
    )

    assert facts.delegation.state == "pending"
    assert facts.delegation.count == 1
    assert facts.delegation.kinds == {"subagent": 1}
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "delegated_work"
    assert facts.working_set == "open"


def test_expired_delegation_evidence_is_unknown_not_an_empty_registry():
    # An observation that aged out is the absence of a claim, never a claim that
    # nothing is running. It must not read as "none" and must not hold the
    # session open.
    facts = _served_with_delegation(
        (
            _delegation_head(
                session_id="session-1",
                run_id="run-1",
                count=3,
                kinds={"subagent": 2, "shell": 1},
                observed_at=NOW - timedelta(hours=2),
                valid_until=NOW - timedelta(hours=1),
            ),
        )
    )

    assert facts.delegation.state == "unknown"
    # The last report's count stays, to be shown as last observed.
    assert facts.delegation.count == 3
    assert facts.delegation.observed_at is not None
    assert facts.working_set != "open"
    assert facts.presentation.primary is None or facts.presentation.primary.key != "delegated_work"


def test_a_reachable_but_empty_registry_is_none_not_unknown():
    # `none` is a positive observation and has to be distinguishable from never
    # having looked, or a client cannot tell "finished" from "no evidence".
    facts = _served_with_delegation(
        (
            _delegation_head(
                session_id="session-1",
                run_id="run-1",
                count=0,
                kinds={},
                observed_at=NOW - timedelta(seconds=5),
                valid_until=NOW + timedelta(minutes=29),
            ),
        )
    )

    assert facts.delegation.state == "none"
    assert facts.presentation.primary.key != "delegated_work"


@pytest.mark.parametrize("archive_state", ["current", "pending", None])
def test_content_coverage_supersedes_pending_response_hint_but_not_pending_archive(archive_state):
    facts = project_transcript_facts(
        session=_session(),
        last_activity_at=NOW,
        has_pending_response_turn=True,
        user_messages=1,
        assistant_messages=1,
        archive_state=archive_state,
        source_revision=181,
        durable_revision=181,
        render_revision=181,
    )

    assert facts.convergence == ("lagging" if archive_state == "pending" else "current")


@pytest.mark.parametrize(
    ("source_revision", "render_revision"),
    [(None, None), (181, None), (None, 181)],
)
def test_unanswered_turn_keeps_conservative_lag_without_both_content_coordinates(source_revision, render_revision):
    facts = project_transcript_facts(
        session=_session(),
        last_activity_at=NOW,
        user_messages=1,
        assistant_messages=0,
        archive_state="current",
        source_revision=source_revision,
        durable_revision=181,
        render_revision=render_revision,
    )

    assert facts.convergence == "lagging"


def test_empty_pending_console_shell_is_current_not_syncing():
    facts = project_transcript_facts(
        session=_session(origin_kind="console", transcript_revision=0),
        last_activity_at=NOW,
        user_messages=0,
        assistant_messages=0,
        archive_state="pending",
        source_revision=None,
        durable_revision=None,
        render_revision=None,
    )

    assert facts.convergence == "current"
    assert facts.searchable is False


def test_zero_revision_pending_console_shell_is_current_not_syncing():
    facts = project_transcript_facts(
        session=_session(origin_kind="console", transcript_revision=0),
        last_activity_at=NOW,
        user_messages=0,
        assistant_messages=0,
        archive_state="pending",
        source_revision=0,
        durable_revision=0,
        render_revision=0,
    )

    assert facts.convergence == "current"
    assert facts.searchable is False


@pytest.mark.parametrize(
    ("turn_state", "expected_run", "expected_primary"),
    [
        ("starting", "starting", "Starting"),
        ("active", "running", "Working"),
    ],
)
def test_console_turn_before_first_provider_phase_is_still_open_and_explained(
    turn_state,
    expected_run,
    expected_primary,
):
    projection = project_console_control(
        closed=False,
        execution_target_available=True,
        turn_state=turn_state,
        machine_online=True,
        adapter_available=True,
        interrupt_adapter_available=False,
    )
    capabilities = replace(
        _capabilities(label="live", live=False, reattach=False),
        control_owned=True,
        turn_state=turn_state,
        can_start_turn=True,
        console_control=projection,
    )

    facts = _facts(
        runtime=None,
        session=_session(origin_kind="console"),
        capabilities=capabilities,
        execution_lifetime="one_shot",
    )

    assert facts.mode == "console"
    assert facts.run is not None and facts.run.lifecycle == expected_run
    assert facts.working_set == "open"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == expected_primary
    assert facts.presentation.access is not None
    assert facts.presentation.access.key == "live_control"


@pytest.mark.parametrize(
    ("blocker", "machine_online", "adapter_available", "closed", "expected_key", "expected_label", "expected_tone"),
    [
        ("adapter_unavailable", True, False, False, "console_no_turn_path", "Can't send", "inactive"),
        ("machine_offline", False, False, False, "machine_offline", "Machine offline", "degraded"),
        ("execution_target_missing", True, True, False, "console_no_target", "No target", "inactive"),
    ],
)
def test_console_access_names_the_turn_blocker_not_a_control_lease(
    blocker,
    machine_online,
    adapter_available,
    closed,
    expected_key,
    expected_label,
    expected_tone,
):
    """Console dispatches turns; it has no lease to degrade.

    Reporting "Control degraded" for a finished Console run on a reachable
    machine that advertises no turn adapter read as a Longhouse fault and told
    the user nothing actionable. Only an unreachable machine is an outage.
    """

    projection = project_console_control(
        closed=closed,
        execution_target_available=blocker != "execution_target_missing",
        turn_state="idle",
        machine_online=machine_online,
        adapter_available=adapter_available,
        interrupt_adapter_available=False,
    )
    assert projection.start_turn_blocked_by == blocker

    facts = _facts(
        runtime=_runtime(phase=None, terminal_state="run_completed"),
        session=_session(origin_kind="console"),
        capabilities=replace(
            _capabilities(label="live", live=False, reattach=False),
            control_owned=True,
            can_start_turn=False,
            start_turn_blocked_by=blocker,
            console_control=projection,
        ),
        execution_lifetime="one_shot",
    )

    assert facts.mode == "console"
    assert facts.presentation.access is not None
    assert facts.presentation.access.key == expected_key
    assert facts.presentation.access.label == expected_label
    assert facts.presentation.access.tone == expected_tone
    assert facts.presentation.access.label != "Control degraded"


def test_closed_console_session_shows_no_access_chip_beside_its_closed_headline():
    """The primary label already says Closed; a second chip adds nothing.

    The Helm ladder used to answer here, and it read the machine channel rather
    than the session, so a closed Console session on a reachable machine
    projected "Live control".
    """

    projection = project_console_control(
        closed=True,
        execution_target_available=True,
        turn_state="idle",
        machine_online=True,
        adapter_available=True,
        interrupt_adapter_available=False,
    )
    facts = _facts(
        runtime=_runtime(phase=None, terminal_state="user_closed"),
        session=_session(origin_kind="console", closed_at=NOW - timedelta(seconds=5)),
        capabilities=replace(
            _capabilities(label="live", live=False, reattach=False),
            control_owned=True,
            can_start_turn=False,
            start_turn_blocked_by="session_closed",
            console_control=projection,
        ),
        execution_lifetime="one_shot",
    )

    assert facts.mode == "console"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Closed"
    assert facts.presentation.access is None


def test_closed_console_session_never_advertises_live_control():
    """`user_closed` writes `closed_at` and leaves `ended_at` NULL.

    A Console blocker computed from `ended_at` alone therefore stays
    `available` on a closed session, which put "Live control" beside "Closed".
    The access chip is decided from the disposition, so both closure paths land
    the same way.
    """

    projection = project_console_control(
        closed=False,  # what an ended_at-only test computes for a user_closed session
        execution_target_available=True,
        turn_state="idle",
        machine_online=True,
        adapter_available=True,
        interrupt_adapter_available=False,
    )
    assert projection.can_start_turn is True

    facts = _facts(
        runtime=_runtime(phase=None, terminal_state="user_closed"),
        session=_session(origin_kind="console", closed_at=NOW - timedelta(seconds=5)),
        capabilities=replace(
            _capabilities(label="live", live=False, reattach=False),
            control_owned=True,
            can_start_turn=True,
            start_turn_blocked_by=None,
            console_control=projection,
        ),
        execution_lifetime="one_shot",
    )

    assert facts.disposition.state == "closed"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Closed"
    assert facts.presentation.access is None


def test_unowned_console_projection_keeps_the_searchable_history_label():
    """Archive and active-list rows are Console-moded with no control at all.

    Routing every Console row to the turn-blocker projector dropped their
    "Search only" chip, because `not_console` is not one of its blockers. Only
    an owned dispatch path answers the Console access question.
    """

    facts = build_archive_session_state_facts(
        session=_session(origin_kind="console", transcript_revision=7),
        capabilities=_capabilities(label="imported", live=False, reattach=False, search=True, run_id=None),
        execution_lifetime="one_shot",
    )

    assert facts.mode == "console"
    assert facts.control.ownership == "unowned"
    assert facts.presentation.access is not None
    assert facts.presentation.access.key == "search_only"


def test_imported_shadow_session_reads_imported_not_activity_unknown():
    """Every session a fresh host imports is Shadow with no run and no live evidence.

    "Activity unknown" on each row of a first screen reads as a fault. The label
    must say what Longhouse holds, and must not claim the session ended or is idle.
    """

    facts = build_archive_session_state_facts(
        session=_session(),
        capabilities=_capabilities(label="imported", live=False, reattach=False, search=True, run_id=None),
    )

    assert facts.mode == "shadow"
    assert facts.run is None
    assert facts.activity.state == "unknown"
    primary = facts.presentation.primary
    assert primary is not None
    assert (primary.key, primary.label, primary.tone) == ("imported", "Imported", "inactive")
    assert facts.presentation.access is not None
    assert facts.presentation.access.key == "search_only"


def test_shadow_session_being_tailed_live_is_not_called_imported():
    facts = _facts(
        runtime=None,
        capabilities=_capabilities(observe=True, live=False, reattach=False, run_id=None),
        liveness=_liveness(managed=False),
    )

    assert facts.mode == "shadow"
    assert facts.transcript.live_observation is True
    assert facts.presentation.primary is None


def test_shadow_session_with_expired_live_evidence_is_not_relabelled_imported():
    """Evidence that arrived and aged out is not "never observed"; it keeps its own wording."""

    facts = _facts(
        runtime=_runtime(phase="idle", confidence="stale"),
        capabilities=_capabilities(observe=True, live=False, reattach=False, run_id=None),
        liveness=_liveness(managed=False),
    )

    assert facts.mode == "shadow"
    assert facts.activity.raw_kind is not None
    primary = facts.presentation.primary
    assert primary is None or primary.key != "imported"


def test_process_gone_ends_run_but_does_not_close_session():
    facts = _facts(
        runtime=_runtime(phase=None, confidence="stale", terminal_state="process_gone"),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
    )

    assert facts.disposition.state == "open"
    assert facts.run is not None
    assert facts.run.lifecycle == "ended"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Ended"


def test_explicit_legacy_run_failure_is_not_presented_as_an_ordinary_end():
    facts = _facts(
        runtime=_runtime(phase=None, confidence="stale", terminal_state="run_failed"),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
    )

    assert facts.run is not None
    assert facts.run.lifecycle == "ended"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.tone == "blocked"


def test_a_failed_run_with_a_sentence_for_a_reason_still_reads_as_failed():
    # Older OMP engines wrote "OMP native session source did not drain
    # completely" where the reason code goes; the session read "Ended".
    facts = _facts(
        runtime=_runtime(
            phase=None,
            confidence="stale",
            terminal_state="run_failed",
            terminal_reason="OMP native session source did not drain completely",
        ),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
    )

    assert facts.run is not None and facts.run.end_reason == "run_failed"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Run failed"


@pytest.mark.parametrize(
    ("phase", "confidence", "expected_key", "expected_label", "expected_tone"),
    [
        (None, "stale", "provider_auth_required", "Sign-in needed", "blocked"),
        ("thinking", "live", "thinking", "Thinking", "thinking"),
    ],
)
def test_provider_auth_failure_yields_to_fresher_activity(phase, confidence, expected_key, expected_label, expected_tone):
    facts = _facts(
        runtime=_runtime(
            phase=phase,
            confidence=confidence,
            terminal_state="run_failed",
            terminal_reason="provider_auth_required",
        ),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
        pause_request={
            "id": "pause-auth",
            "kind": "structured_question",
            "status": "pending",
            "occurred_at": NOW - timedelta(seconds=4),
            "can_respond": False,
        },
    )

    assert facts.disposition.state == "open"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == expected_key
    assert facts.presentation.primary.label == expected_label
    assert facts.presentation.primary.tone == expected_tone

    assert facts.pending_interaction is not None
    assert facts.pending_interaction.can_respond is False
    assert facts.has_answerable_pending_interaction is False
    display = build_compat_runtime_display_response(
        session_state=facts,
        pause_request=None,
        now=NOW,
    )
    assert display.needs_attention is False


def test_answerable_interaction_owns_primary_over_provider_auth_failure():
    facts = _facts(
        runtime=_runtime(
            phase=None,
            confidence="stale",
            terminal_state="run_failed",
            terminal_reason="provider_auth_required",
        ),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
        pause_request={
            "id": "pause-auth-question",
            "kind": "structured_question",
            "status": "pending",
            "occurred_at": NOW - timedelta(seconds=4),
            "can_respond": True,
        },
    )

    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "needs_answer"
    assert facts.has_answerable_pending_interaction is True


def test_live_delegation_outlives_provider_auth_failure():
    delegation = SessionDelegationFacts(
        state="pending",
        count=1,
        kinds={"subagent": 1},
        observed_at=NOW - timedelta(seconds=5),
        valid_until=NOW + timedelta(minutes=5),
    )
    facts = _facts(
        runtime=_runtime(
            phase="idle",
            confidence="live",
            terminal_state="run_failed",
            terminal_reason="provider_auth_required",
        ),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
        delegation=delegation,
    )

    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "delegated_work"


def test_explicit_user_close_dominates_all_other_axes():
    facts = _facts(
        runtime=_runtime(phase="running", terminal_state="user_closed", tool="Bash"),
        session=_session(ended_at=NOW),
    )

    assert facts.disposition.state == "closed"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Closed"


def test_no_run_means_no_primary_runtime_claim():
    facts = _facts(
        runtime=None,
        capabilities=_capabilities(label="imported", live=False, reattach=False, search=True, run_id=None),
        liveness=_liveness(managed=False),
    )

    assert facts.run is None
    # The headline names the provenance, not an activity: no "Idle", no "Ended".
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "imported"
    assert facts.activity.state == "unknown"
    assert facts.presentation.access is not None
    assert facts.presentation.access.label == "Search only"


def test_launch_attempt_is_separate_from_activity_and_run():
    launching = _facts(
        runtime=None,
        capabilities=_capabilities(label="imported", live=False, reattach=False, search=False, run_id=None),
        liveness=_liveness(managed=False),
        launch_state="launching",
        execution_lifetime="one_shot",
    )
    failed = _facts(
        runtime=None,
        capabilities=_capabilities(label="imported", live=False, reattach=False, search=False, run_id=None),
        liveness=_liveness(managed=False),
        launch_state="launch_failed",
        launch_error_code="provider_unavailable",
        launch_error_message="Provider did not start",
        execution_lifetime="one_shot",
    )

    assert launching.mode == "console"
    assert launching.launch is not None and launching.launch.state == "pending"
    assert launching.run is not None and launching.run.lifecycle == "starting"
    assert launching.activity.state == "unknown"
    assert launching.presentation.primary is not None
    assert launching.presentation.primary.label == "Starting"
    assert failed.launch is not None and failed.launch.state == "failed"
    assert failed.run is None
    assert failed.presentation.primary is not None
    assert failed.presentation.primary.label == "Launch failed"


def test_shadow_fresh_activity_is_observe_only_not_managed():
    facts = _facts(
        runtime=_runtime(phase="thinking", source="claude_hook"),
        capabilities=_capabilities(
            label="search-only",
            live=False,
            reattach=False,
            observe=True,
            search=False,
            run_id="00000000-0000-0000-0000-000000000004",
        ),
        liveness=_liveness(managed=False, process="observed"),
    )

    assert facts.mode == "shadow"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Thinking"
    assert facts.presentation.access is not None
    assert facts.presentation.access.label == "Observe only"


def test_expired_control_demotes_actions_without_changing_activity():
    facts = _facts(
        runtime=_runtime(phase="thinking"),
        liveness=_liveness(expires_at=NOW - timedelta(milliseconds=1)),
    )

    assert facts.activity.state == "thinking"
    assert facts.control.connection == "unknown"
    assert facts.control.actions.send_input.state == "unknown"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Thinking"
    assert facts.presentation.access is not None
    assert facts.presentation.access.label == "Control unknown"


def test_degraded_control_revokes_commands_without_changing_activity_or_ownership():
    capabilities = replace(_capabilities(), connection_state="degraded")
    facts = _facts(runtime=_runtime(phase="thinking"), capabilities=capabilities)

    assert facts.mode == "helm"
    assert facts.activity.state == "thinking"
    assert facts.control.ownership == "owned"
    assert facts.control.connection == "degraded"
    assert facts.control.actions.send_input.state == "unavailable"
    assert facts.control.actions.interrupt.state == "unavailable"
    assert facts.control.actions.terminate.state == "unavailable"
    assert facts.presentation.access is not None
    assert facts.presentation.access.label == "Control degraded"


def test_control_lease_generation_is_stable_current_evidence_not_activity():
    first = _facts(runtime=_runtime(phase="thinking"))
    second = _facts(runtime=_runtime(phase="idle"))

    assert first.control.lease_generation == second.control.lease_generation
    assert first.control.lease_generation == f"7:{(NOW - timedelta(minutes=1)).isoformat()}"
    assert first.activity.state == "thinking"
    assert second.activity.state == "quiescent"


def test_unknown_provider_phase_is_preserved_but_not_coerced_to_idle():
    facts = _facts(runtime=_runtime(phase="provider_magic"))

    assert facts.activity.state == "unknown"
    assert facts.activity.raw_kind == "provider_magic"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Activity unknown"


@pytest.mark.parametrize("provider", sorted(managed_provider_names()))
def test_every_managed_provider_projects_the_same_semantic_axes(provider):
    facts = _facts(
        session=_session(provider=provider),
        runtime=_runtime(phase="running", tool="Bash"),
    )

    assert facts.activity.state == "executing"
    assert facts.activity.raw_kind == "running"
    assert facts.control.connection == "connected"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "executing"
    assert facts.presentation.access is not None
    assert facts.presentation.access.key == "live_control"


def _working_set_facts(
    *,
    disposition_state="open",
    activity_state="quiescent",
    terminal_attached=None,
    interaction=None,
    mode="unknown",
    run_lifecycle=None,
):
    """Exercise the working-set rule directly, without a full facts build.

    The rule is small and load-bearing enough that it deserves tests that
    cannot drift with unrelated projection changes.
    """
    from zerg.services.session_state_contract import SessionActionAvailability
    from zerg.services.session_state_contract import SessionActivityFacts
    from zerg.services.session_state_contract import SessionControlActions
    from zerg.services.session_state_contract import SessionControlFacts
    from zerg.services.session_state_contract import SessionDispositionFacts
    from zerg.services.session_state_contract import SessionRunFacts
    from zerg.services.session_state_contract import _working_set

    unavailable = SessionActionAvailability(state="unavailable", reason="test")
    return _working_set(
        mode=mode,
        run=SessionRunFacts(lifecycle=run_lifecycle) if run_lifecycle else None,
        disposition=SessionDispositionFacts(state=disposition_state),
        activity=SessionActivityFacts(state=activity_state),
        control=SessionControlFacts(
            ownership="owned",
            connection="connected",
            terminal_attached=terminal_attached,
            actions=SessionControlActions(
                send_input=unavailable,
                interrupt=unavailable,
                terminate=unavailable,
                reattach=unavailable,
                resume=unavailable,
            ),
        ),
        interaction=interaction,
    )


def test_attached_terminal_puts_a_session_in_the_working_set():
    assert _working_set_facts(terminal_attached=True) == "open"


def test_idle_session_without_a_terminal_is_history_despite_live_control():
    # The regression this whole tier exists for: control liveness outlives
    # terminals, so a connected-but-unattended session must not be promoted.
    assert _working_set_facts(terminal_attached=False) == "history"


def test_unobservable_attachment_does_not_promote():
    # None means "this provider cannot observe attachment", which is not
    # evidence of a terminal. Promoting on it would resurrect the old bug for
    # every provider lacking the signal.
    assert _working_set_facts(terminal_attached=None) == "history"


@pytest.mark.parametrize("state", ["thinking", "executing"])
def test_in_flight_work_is_in_the_working_set_without_a_terminal(state):
    # Console dispatches have no terminal by construction.
    assert _working_set_facts(activity_state=state, terminal_attached=None) == "open"


def test_blocked_on_the_user_is_in_the_working_set():
    from zerg.services.session_state_contract import SessionPendingInteractionFacts

    interaction = SessionPendingInteractionFacts(id="q1", kind="question")
    assert _working_set_facts(terminal_attached=None, interaction=interaction) == "open"


@pytest.mark.parametrize("mode", ["helm", "shadow"])
def test_ended_terminal_run_is_history_whatever_it_last_reported(mode):
    # Ctrl-C ends a Helm run. A hook phase or attachment fact from just before
    # the exit must not hold it on the live shelf until that fact expires.
    assert _working_set_facts(mode=mode, run_lifecycle="ended", activity_state="executing", terminal_attached=True) == "history"


def test_console_session_outlives_its_ended_turn():
    assert _working_set_facts(mode="console", run_lifecycle="ended", activity_state="executing") == "open"


def test_closed_session_is_history_even_while_attached():
    assert (
        _working_set_facts(
            disposition_state="closed",
            activity_state="executing",
            terminal_attached=True,
        )
        == "history"
    )


def test_console_run_stops_claiming_work_once_its_activity_evidence_expires():
    """A Console turn whose terminal signal never arrived must not read as live.

    `live_console_turns` is durable, so a run whose end-of-run terminal signal
    was lost in transit stays `active` forever. Presenting that row as "Working"
    told the user an agent had been running for ten hours when it had finished
    minutes after they last heard from it.
    """

    projection = project_console_control(
        closed=False,
        execution_target_available=True,
        turn_state="active",
        machine_online=True,
        adapter_available=True,
        interrupt_adapter_available=False,
    )
    capabilities = replace(
        _capabilities(label="live", live=False, reattach=False),
        control_owned=True,
        turn_state="active",
        can_start_turn=True,
        console_control=projection,
    )
    facts = _facts(
        # Evidence that arrived and then aged out, which is what a run that
        # stopped emitting looks like.
        runtime=_runtime(phase="running", confidence="stale", tool="Bash"),
        session=_session(origin_kind="console"),
        capabilities=capabilities,
        execution_lifetime="one_shot",
    )

    assert facts.mode == "console"
    assert facts.run is not None and facts.run.lifecycle == "running"
    assert facts.activity.state == "unknown"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "no_recent_activity"
    assert facts.presentation.primary.label == "Last observed running a tool"
    # An unclosed Console session stays on the desk (Open) until explicitly marked Done,
    # even after stale work evidence expires. Once marked Done, stale running evidence
    # must not keep it open.
    assert facts.working_set == "open"

    done_facts = _facts(
        runtime=_runtime(phase="running", confidence="stale", tool="Bash"),
        session=_session(origin_kind="console", done_at=NOW),
        capabilities=capabilities,
        execution_lifetime="one_shot",
    )
    assert done_facts.working_set == "history"


def test_console_done_at_and_unread_working_set_precedence():
    """Console desk membership follows explicit done_at precedence and keeps unread inside Open."""
    result_t1 = NOW - timedelta(minutes=5)
    result_t2 = NOW - timedelta(minutes=1)

    # Unclosed Console session with a settled result stays Open and Unread.
    settled_open = _facts(
        session=_session(
            origin_kind="console",
            last_console_result_at=result_t1,
            last_console_result_outcome="completed",
            done_at=None,
            last_read_at=None,
        ),
        execution_lifetime="one_shot",
    )
    assert settled_open.working_set == "open"
    assert settled_open.unread is True

    # Reading clears unread in place while keeping the Console session Open.
    settled_read = _facts(
        session=_session(
            origin_kind="console",
            last_console_result_at=result_t1,
            last_console_result_outcome="completed",
            done_at=None,
            last_read_at=result_t1,
        ),
        execution_lifetime="one_shot",
    )
    assert settled_read.working_set == "open"
    assert settled_read.unread is False

    # Marking Done moves it to History and suppresses unread, even if background delegation lingers.
    settled_done = _facts(
        session=_session(
            origin_kind="console",
            last_console_result_at=result_t1,
            last_console_result_outcome="completed",
            done_at=result_t1,
            last_read_at=None,
        ),
        execution_lifetime="one_shot",
        delegation=SessionDelegationFacts(state="pending", count=1, kinds={"monitor": 1}),
    )
    assert settled_done.working_set == "history"
    assert settled_done.unread is False
    assert settled_done.done_at == result_t1

    # A newer result after done_at re-opens the Console session automatically as Open + Unread.
    reopened = _facts(
        session=_session(
            origin_kind="console",
            last_console_result_at=result_t2,
            last_console_result_outcome="completed",
            done_at=result_t1,
            last_read_at=result_t1,
        ),
        execution_lifetime="one_shot",
    )
    assert reopened.working_set == "open"
    assert reopened.unread is True


def _primary_for_helm_idle(*, connection, terminal_attached):
    """Exercise `_primary` directly for the terminal-attachment leg of the Helm
    idle-persistence override, which the served (catalogd) path can populate
    but the cold `_control()` path never does -- so it is unreachable through
    `_facts()`. See `session_state_facts_projector._project_control`, which
    carries `terminal_attached` through verbatim.
    """
    from zerg.services.session_state_contract import SessionActionAvailability
    from zerg.services.session_state_contract import SessionActivityFacts
    from zerg.services.session_state_contract import SessionControlActions
    from zerg.services.session_state_contract import SessionControlFacts
    from zerg.services.session_state_contract import SessionDelegationFacts
    from zerg.services.session_state_contract import SessionDispositionFacts
    from zerg.services.session_state_contract import SessionRunFacts
    from zerg.services.session_state_contract import SessionTranscriptFacts
    from zerg.services.session_state_contract import _primary

    unavailable = SessionActionAvailability(state="unavailable", reason="test")
    control = SessionControlFacts(
        ownership="owned",
        connection=connection,
        terminal_attached=terminal_attached,
        actions=SessionControlActions(
            send_input=unavailable,
            interrupt=unavailable,
            terminate=unavailable,
            reattach=unavailable,
            resume=unavailable,
        ),
    )
    return _primary(
        mode="helm",
        disposition=SessionDispositionFacts(state="open"),
        launch=None,
        run=SessionRunFacts(lifecycle="running"),
        activity=SessionActivityFacts(state="unknown", raw_kind="idle", observed_at=NOW),
        delegation=SessionDelegationFacts(),
        control=control,
        interaction=None,
        transcript=SessionTranscriptFacts(convergence="current"),
    )


def test_helm_idle_stays_idle_on_an_attached_terminal_alone():
    """An attached terminal is fresh evidence on its own axis from the control
    lease (see `SessionControlFacts.terminal_attached`); either one being fresh
    is enough to keep a Helm idle session plain "Idle", per the same 2026-09
    product decision as `test_helm_idle_with_a_live_control_lease_stays_plain_idle`.
    """

    primary = _primary_for_helm_idle(connection="unknown", terminal_attached=True)

    assert primary is not None
    assert primary.key == "idle"
    assert primary.label == "Idle"
    assert primary.tone == "idle"


def test_helm_idle_falls_back_when_neither_lease_nor_terminal_is_fresh():
    """Mirrors `test_activity_unknown_when_the_control_lease_has_gone_stale`:
    the pre-existing "no_recent_activity" branch also requires a connected or
    degraded connection outside Console, so a disconnected control path with
    no attached terminal already fell to "Activity unknown", not "Last
    observed idle" -- the idle-persistence override does not change that.
    """
    primary = _primary_for_helm_idle(connection="unknown", terminal_attached=None)

    assert primary is not None
    assert primary.key == "activity_unknown"
    assert primary.label == "Activity unknown"


def test_branch_availability_is_narrower_than_resume():
    """Branching needs more than a resumable session.

    Resume proves the machine, contract, provider and workspace still line up.
    A branch additionally needs a provider that can fork, and a parent whose
    approvals a Console turn can carry -- Console disables them entirely.
    """

    from zerg.services.session_state_contract import SessionActionAvailability
    from zerg.services.session_state_facts_projector import _branch_action_availability

    available = SessionActionAvailability(state="available")
    bypass = {"catalog": {"permission_mode": "bypass", "permission_mode_source": "launch_plan"}}

    assert _branch_action_availability(bypass, resume=available, supported_operations={"fork_thread"}).state == "available"

    # A refusal to resume is a refusal to branch, reported with the same reason
    # so the client never has to translate one into the other.
    blocked = _branch_action_availability(
        bypass,
        resume=SessionActionAvailability(state="unavailable", reason="machine_offline"),
        supported_operations={"fork_thread"},
    )
    assert blocked.state == "unavailable" and blocked.reason == "machine_offline"

    no_fork = _branch_action_availability(bypass, resume=available, supported_operations=set())
    assert no_fork.reason == "fork_unsupported"

    # A stored bypass with no recorded source may only mean nobody said
    # otherwise. Absence of evidence is not permission.
    unknown = _branch_action_availability(
        {"catalog": {"permission_mode": "bypass"}},
        resume=available,
        supported_operations={"fork_thread"},
    )
    assert unknown.reason == "permission_mode_unknown"

    # A branch is a Console session (always bypass), so the parent's own
    # posture, including a Helm parent that kept the user's settings, is fine.
    helm_parent = _branch_action_availability(
        {"catalog": {"permission_mode": "provider_local", "permission_mode_source": "launch_plan"}},
        resume=available,
        supported_operations={"fork_thread"},
    )
    assert helm_parent.state == "available"


@pytest.mark.parametrize(
    ("phase", "tool", "state", "label"),
    [("running", "Bash", "executing", "Running a command"), ("thinking", None, "thinking", "Thinking")],
)
def test_helm_turn_phase_outlives_its_window_while_the_control_lease_is_live(phase, tool, state, label):
    """A 10-minute build or a long model reply is still what was last observed.

    A managed Helm session's hooks report every way out of thinking/running,
    so while its lease renews, the phase holds on the lease's horizon instead
    of decaying to "Last observed ..." after the short phase window.
    """

    lease_until = NOW + timedelta(minutes=5)
    facts = _facts(
        runtime=_runtime(phase=phase, confidence="stale", tool=tool),
        liveness=_liveness(expires_at=lease_until),
    )

    assert facts.mode == "helm"
    assert facts.activity.state == state
    assert facts.activity.valid_until == lease_until
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == label


def test_helm_turn_phase_holds_on_a_degraded_but_unexpired_lease():
    lease_until = NOW + timedelta(minutes=5)
    liveness = _liveness(expires_at=lease_until)
    capabilities = dataclasses.replace(_capabilities(), connection_state="degraded")
    facts = _facts(
        runtime=_runtime(phase="running", confidence="stale", tool="Bash"),
        liveness=liveness,
        capabilities=capabilities,
    )

    assert facts.control.connection == "degraded"
    assert facts.activity.state == "executing"
    assert facts.activity.valid_until == lease_until


@pytest.mark.parametrize(
    ("phase", "tool"),
    [("running", "Bash"), ("thinking", None)],
)
def test_helm_turn_phase_is_superseded_by_a_later_transcript(phase, tool):
    """A lost turn-end must not leave "Thinking" live for as long as the lease.

    2026-11-12: an OMP Helm session's `thinking` latched at its first prompt,
    the exit signal never arrived, and the lease kept renewing, so the session
    read "Thinking for 2 hours" while its terminal sat idle and its transcript
    had moved on. A transcript newer than the phase supersedes it.
    """

    lease_until = NOW + timedelta(minutes=5)
    facts = _facts(
        runtime=_runtime(phase=phase, confidence="stale", tool=tool),
        liveness=_liveness(expires_at=lease_until),
        last_activity_at=NOW - timedelta(seconds=5) + timedelta(minutes=1),
        now=NOW + timedelta(minutes=1),
    )

    assert facts.mode == "helm"
    assert facts.activity.state == "unknown"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label not in {"Thinking", "Running a command"}


def test_helm_turn_phase_still_holds_when_the_transcript_is_the_same_moment():
    lease_until = NOW + timedelta(minutes=5)
    facts = _facts(
        runtime=_runtime(phase="thinking", confidence="stale"),
        liveness=_liveness(expires_at=lease_until),
        last_activity_at=NOW - timedelta(seconds=5) + timedelta(seconds=10),
    )

    assert facts.activity.state == "thinking"


def test_helm_turn_phase_decays_once_the_control_lease_is_gone():
    facts = _facts(
        runtime=_runtime(phase="running", confidence="stale", tool="Bash"),
        liveness=_liveness(expires_at=NOW - timedelta(seconds=1)),
    )

    assert facts.activity.state == "unknown"
    assert facts.presentation.primary is None or facts.presentation.primary.label != "Running a command"


@pytest.mark.parametrize("terminal_reason", ["provider_auth_missing", "provider_auth_invalid"])
def test_typed_provider_auth_failures_keep_the_sign_in_presentation(terminal_reason):
    facts = _facts(
        runtime=_runtime(
            phase=None,
            confidence="stale",
            terminal_state="run_failed",
            terminal_reason=terminal_reason,
        ),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
    )

    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "provider_auth_required"
    assert facts.presentation.primary.label == "Sign-in needed"


@pytest.mark.parametrize(
    ("kind", "expected_label"),
    [
        ("shell", "1 background command"),
        ("monitor", "1 monitor still running"),
    ],
)
def test_passive_shell_or_monitor_delegation_stays_open_with_idle_tone_and_quiet_signal(kind, expected_label):
    delegation_until = NOW + timedelta(minutes=5)
    facts = _facts(
        runtime=_runtime(phase="idle", confidence="live"),
        delegation=SessionDelegationFacts(
            state="pending",
            count=1,
            kinds={kind: 1},
            items=[SessionDelegationTaskResponse(id=f"{kind}-1", kind=kind, status="running", description="Wait on build")],
            observed_at=NOW - timedelta(seconds=5),
            valid_until=delegation_until,
        ),
    )

    assert facts.working_set == "open"
    assert facts.delegation.state == "pending"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "delegated_work"
    assert facts.presentation.primary.label == expected_label
    assert facts.presentation.primary.tone == "idle"
    assert facts.presentation.signal.state == "quiet"
    assert facts.presentation.signal.valid_until == delegation_until


def test_waiting_subagent_is_idle_quiet_and_running_subagent_with_shell_is_active_working():
    delegation_until = NOW + timedelta(minutes=5)
    waiting_facts = _facts(
        runtime=_runtime(phase="idle", confidence="live"),
        delegation=SessionDelegationFacts(
            state="pending",
            count=1,
            kinds={"subagent": 1},
            items=[SessionDelegationTaskResponse(id="ag-wait", kind="subagent", status="waiting", description="Paused")],
            observed_at=NOW - timedelta(seconds=5),
            valid_until=delegation_until,
        ),
    )
    assert waiting_facts.working_set == "open"
    assert waiting_facts.presentation.primary is not None
    assert waiting_facts.presentation.primary.key == "delegated_work"
    assert waiting_facts.presentation.primary.tone == "idle"
    assert waiting_facts.presentation.signal.state == "quiet"
    assert waiting_facts.presentation.signal.valid_until == delegation_until

    mixed_facts = _facts(
        runtime=_runtime(phase="idle", confidence="live"),
        delegation=SessionDelegationFacts(
            state="pending",
            count=2,
            kinds={"subagent": 1, "shell": 1},
            items=[
                SessionDelegationTaskResponse(id="sh-1", kind="shell", status="running", description="Tail logs"),
                SessionDelegationTaskResponse(id="ag-run", kind="subagent", status="running", description="Audit"),
            ],
            observed_at=NOW - timedelta(seconds=5),
            valid_until=delegation_until,
        ),
    )
    assert mixed_facts.working_set == "open"
    assert mixed_facts.presentation.primary is not None
    assert mixed_facts.presentation.primary.key == "delegated_work"
    assert mixed_facts.presentation.primary.tone == "active"
    assert mixed_facts.presentation.signal.state == "working"
    assert mixed_facts.presentation.signal.valid_until == delegation_until


def _with_turn(facts, turn):
    from zerg.services.session_state_contract import assemble_session_state_facts

    return assemble_session_state_facts(
        mode=facts.mode,
        disposition=facts.disposition,
        launch=facts.launch,
        run=facts.run,
        activity=facts.activity,
        delegation=facts.delegation,
        control=facts.control,
        pending_interaction=facts.pending_interaction,
        transcript=facts.transcript,
        host=facts.host,
        turn=turn,
    )


def test_parallel_running_calls_read_as_one_served_count():
    """Web and iOS both show the served label, so the count is decided here."""
    from zerg.services.session_state_contract import SessionTurnFacts

    running = _facts(runtime=_runtime(phase="running", tool="Bash"))
    assert running.presentation.primary.label == "Running a command"

    parallel = _with_turn(running, SessionTurnFacts(started_at=NOW, active_call_count=3))
    assert parallel.presentation.primary.key == "executing"
    assert parallel.presentation.primary.label == "3 calls running"
    assert parallel.turn.active_call_count == 3

    single = _with_turn(running, SessionTurnFacts(started_at=NOW, active_call_count=1))
    assert single.presentation.primary.label == "Running a command"

    # Open calls never speak for a session that is not executing.
    idle = _with_turn(_facts(runtime=_runtime(phase="idle")), SessionTurnFacts(active_call_count=3))
    assert idle.presentation.primary.label == "Idle"


def test_plan_approval_reads_needs_approval_not_needs_your_answer():
    facts = _facts(
        runtime=_runtime(phase="needs_user"),
        pause_request={
            "id": "pause-plan",
            "kind": "plan_approval",
            "status": "pending",
            "occurred_at": NOW - timedelta(seconds=4),
            "can_respond": True,
        },
    )
    assert facts.presentation.primary.key == "needs_approval"
    assert facts.presentation.primary.label == "Needs approval"


@pytest.mark.parametrize(
    ("progress", "step"),
    [
        ({"last_intent": "Checking the migration", "current_tool": "Bash"}, "Checking the migration"),
        ({"current_tool": "Bash"}, "Running a command"),
        # A command line in the tool slot reads as a command, never raw text.
        ({"current_tool": "sleep 6"}, "Running a command"),
        ({"current_tool": "mcp__trove__search_personal_memory"}, "Using search personal memory"),
        ({"status": "thinking"}, "Thinking"),
        ({"status": "running"}, None),
    ],
)
def test_delegation_progress_serves_its_step_label(progress, step):
    from zerg.services.session_state_contract import SessionDelegationProgress

    assert SessionDelegationProgress(**progress).step_label == step
    # A round trip derives the same label.
    dumped = SessionDelegationProgress(**progress).model_dump(mode="json")
    assert SessionDelegationProgress.model_validate(dumped).step_label == step


def test_stored_step_label_never_freezes_the_step():
    """Stored progress is merged and revalidated; a carried label must not win."""
    from zerg.services.session_state_contract import SessionDelegationProgress

    stored = SessionDelegationProgress(current_tool="Bash").model_dump(mode="json", exclude_none=True)
    merged = {**stored, "last_intent": "Editing the parser"}
    assert SessionDelegationProgress.model_validate(merged).step_label == "Editing the parser"


@pytest.mark.parametrize(
    ("observed", "raw_kind", "key", "label"),
    [
        # Thinking reported after the run ended, then expired: the last thing seen was work.
        (NOW, "thinking", "no_recent_activity", "Last observed thinking"),
        (NOW, "running", "no_recent_activity", "Last observed running a tool"),
        # Thinking from before the run ended is that run's, and the run is over.
        (NOW - timedelta(hours=2), "thinking", "idle", "Idle"),
    ],
)
def test_expired_work_reported_after_the_run_ended_is_not_idle(observed, raw_kind, key, label):
    """A Console agent woken by its own background job works with no run open.
    When its "thinking" report expired, the session read "Idle" until the next
    report, flipping Idle and Thinking all day (2026-12-07, a fine-tuning agent)."""
    from zerg.services.session_state_contract import SessionActionAvailability
    from zerg.services.session_state_contract import SessionActivityFacts
    from zerg.services.session_state_contract import SessionControlActions
    from zerg.services.session_state_contract import SessionControlFacts
    from zerg.services.session_state_contract import SessionDispositionFacts
    from zerg.services.session_state_contract import SessionRunFacts
    from zerg.services.session_state_contract import SessionTranscriptFacts
    from zerg.services.session_state_contract import _primary

    unavailable = SessionActionAvailability(state="unavailable", reason="test")
    primary = _primary(
        mode="console",
        disposition=SessionDispositionFacts(state="open"),
        launch=None,
        run=SessionRunFacts(lifecycle="ended", ended_at=NOW - timedelta(hours=1)),
        activity=SessionActivityFacts(state="unknown", raw_kind=raw_kind, observed_at=observed),
        delegation=SessionDelegationFacts(),
        control=SessionControlFacts(
            ownership="owned",
            connection="not_applicable",
            actions=SessionControlActions(
                send_input=unavailable,
                interrupt=unavailable,
                terminate=unavailable,
                reattach=unavailable,
                resume=unavailable,
            ),
        ),
        interaction=None,
        transcript=SessionTranscriptFacts(convergence="current"),
    )

    assert primary is not None
    assert (primary.key, primary.label) == (key, label)


@pytest.mark.parametrize(
    ("raw_kind", "observed", "expected"),
    [
        # Thinking reported after the owner marked it Done, then expired between events: still Open.
        ("thinking", NOW, "open"),
        ("running", NOW, "open"),
        # The last thing seen after Done was the agent going idle: History.
        ("idle", NOW, "history"),
        # Work from before it was marked Done does not reopen it.
        ("thinking", NOW - timedelta(days=2), "history"),
    ],
)
def test_work_reported_after_done_keeps_a_console_session_open_between_reports(raw_kind, observed, expected):
    """2026-12-07: a fine-tuning agent woken by its own jobs dropped from Open to
    History each time its thinking report expired, and came back on the next one."""
    from zerg.services.session_state_contract import SessionActionAvailability
    from zerg.services.session_state_contract import SessionActivityFacts
    from zerg.services.session_state_contract import SessionControlActions
    from zerg.services.session_state_contract import SessionControlFacts
    from zerg.services.session_state_contract import SessionDispositionFacts
    from zerg.services.session_state_contract import SessionRunFacts
    from zerg.services.session_state_contract import _working_set

    unavailable = SessionActionAvailability(state="unavailable", reason="test")
    assert (
        _working_set(
            mode="console",
            run=SessionRunFacts(lifecycle="ended", ended_at=NOW - timedelta(days=1)),
            disposition=SessionDispositionFacts(state="open"),
            activity=SessionActivityFacts(state="unknown", raw_kind=raw_kind, observed_at=observed),
            control=SessionControlFacts(
                ownership="owned",
                connection="not_applicable",
                actions=SessionControlActions(
                    send_input=unavailable,
                    interrupt=unavailable,
                    terminate=unavailable,
                    reattach=unavailable,
                    resume=unavailable,
                ),
            ),
            interaction=None,
            last_console_result_at=NOW - timedelta(days=1, hours=1),
            done_at=NOW - timedelta(days=1),
        )
        == expected
    )


@pytest.mark.parametrize(
    ("terminal_reason", "label"),
    [
        ("provider_quota_exceeded", "Usage limit reached"),
        ("provider_rate_limited", "Rate limited"),
        ("provider_model_unavailable", "Model unavailable"),
        ("provider_unavailable", "Provider unavailable"),
        ("provider_unreachable", "Provider unreachable"),
        ("provider_crashed", "Provider crashed"),
        ("provider_error", "Provider error"),
    ],
)
def test_a_run_ended_by_a_provider_failure_says_which(terminal_reason, label):
    """2026-12-08: a Codex Console turn with no credits read as finished. It must read as the failure it was."""

    facts = _facts(
        runtime=_runtime(phase=None, confidence="stale", terminal_state="run_failed", terminal_reason=terminal_reason),
        session=_session(ended_at=NOW - timedelta(seconds=2)),
    )

    assert facts.presentation.primary is not None
    # Only an unavailable model has its own key: it is the one failure where the
    # clients offer another model, so they must never have to guess it.
    key = "provider_model_unavailable" if terminal_reason == "provider_model_unavailable" else "provider_error"
    assert (facts.presentation.primary.key, facts.presentation.primary.label, facts.presentation.primary.tone) == (
        key,
        label,
        "blocked",
    )
    assert facts.presentation.signal.state == "attention"


def _fact(kind: str, at: datetime, position: int, **payload):
    return {"kind": kind, "at": at.isoformat(), "source_position": position, "payload": payload}


def test_the_transcript_newest_failed_step_is_the_provider_failure():
    from zerg.services.session_state_facts_projector import project_provider_failure

    failed = _fact("step.api_error", NOW - timedelta(seconds=5), 9, error="insufficient_quota: You exceeded your current quota")
    earlier_usage = _fact("step.usage", NOW - timedelta(seconds=60), 3, output_tokens=4)
    asked = NOW - timedelta(seconds=8)
    failure = project_provider_failure([earlier_usage, failed], turn_started_at=asked, last_user_input_at=asked)
    assert failure is not None and failure.failure_class == "quota"

    # A step that succeeded after it clears it.
    later_usage = _fact("step.usage", NOW - timedelta(seconds=1), 12, output_tokens=4)
    assert project_provider_failure([failed, later_usage], turn_started_at=None, last_user_input_at=None) is None
    # So does a newer message, typed in the terminal (providers that report no usage: OpenCode)...
    assert project_provider_failure([failed], turn_started_at=NOW - timedelta(seconds=2), last_user_input_at=None) is None
    # ...or sent from Longhouse, whose clock may run a little ahead of the provider's.
    assert project_provider_failure([failed], turn_started_at=asked, last_user_input_at=NOW + timedelta(seconds=1)) is None
    assert project_provider_failure([failed], turn_started_at=asked, last_user_input_at=NOW - timedelta(seconds=3)) is not None
    assert project_provider_failure([earlier_usage], turn_started_at=None, last_user_input_at=None) is None


def test_a_helm_provider_left_on_a_failure_reads_as_it_not_idle():
    from zerg.services.session_state_contract import ProviderFailureFacts
    from zerg.services.session_state_contract import _primary

    facts = _facts(runtime=_runtime(phase="idle", confidence="live"))
    primary = _primary(
        mode=facts.mode,
        disposition=facts.disposition,
        launch=facts.launch,
        run=facts.run,
        activity=facts.activity,
        delegation=facts.delegation,
        control=facts.control,
        interaction=None,
        transcript=facts.transcript,
        provider_failure=ProviderFailureFacts(failure_class="rate_limit", observed_at=NOW),
    )
    assert primary is not None and (primary.key, primary.label, primary.tone) == ("provider_error", "Rate limited", "blocked")
    auth = _primary(
        mode=facts.mode,
        disposition=facts.disposition,
        launch=facts.launch,
        run=facts.run,
        activity=facts.activity,
        delegation=facts.delegation,
        control=facts.control,
        interaction=None,
        transcript=facts.transcript,
        provider_failure=ProviderFailureFacts(failure_class="auth", observed_at=NOW),
    )
    assert auth is not None and auth.key == "provider_auth_required"


def test_a_turn_whose_requests_keep_failing_reads_as_the_failure_not_thinking():
    """Antigravity retries an exhausted quota nine times inside one open turn; that turn is not thinking."""

    from zerg.services.session_state_contract import ProviderFailureFacts
    from zerg.services.session_state_contract import _primary

    facts = _facts(runtime=_runtime(phase="thinking", confidence="live"))
    assert facts.activity.state == "thinking"

    def primary_with(failure):
        return _primary(
            mode=facts.mode,
            disposition=facts.disposition,
            launch=facts.launch,
            run=facts.run,
            activity=facts.activity,
            delegation=facts.delegation,
            control=facts.control,
            interaction=None,
            transcript=facts.transcript,
            provider_failure=failure,
        )

    retrying = primary_with(ProviderFailureFacts(failure_class="quota", observed_at=NOW))
    assert retrying is not None and (retrying.key, retrying.label) == ("provider_error", "Usage limit reached")
    assert primary_with(None).key == "thinking"


def _task(task_id: str, kind: str, status: str = "running", parent: str | None = None) -> SessionDelegationTaskResponse:
    return SessionDelegationTaskResponse(id=task_id, kind=kind, status=status, parent_agent_id=parent)


@pytest.mark.parametrize(
    ("items", "label", "summary"),
    [
        # A working agent's own command is part of the agent's work.
        (
            [_task("ag-1", "subagent"), _task("sh-1", "shell", parent="ag-1"), _task("sh-2", "shell")],
            "1 agent · 1 command still running",
            "1 agent · 1 command running",
        ),
        # A finished agent's leftover command is what is left running; the agent is not counted again.
        (
            [_task("sh-main", "shell"), _task("ag-done", "subagent", "waiting"), _task("sh-left", "shell", parent="ag-done")],
            "2 commands still running (1 left by a finished agent)",
            "2 commands running (1 left by a finished agent)",
        ),
        # A nested agent still at work under a finished one counts instead of it.
        (
            [_task("ag-done", "subagent", "waiting"), _task("ag-child", "subagent", parent="ag-done")],
            "1 agent still running (1 left by a finished agent)",
            "1 agent running (1 left by a finished agent)",
        ),
        # A finished (completed) agent's leftover command is a leftover too.
        (
            [_task("ag-done", "subagent", "completed"), _task("sh-left", "shell", parent="ag-done")],
            "1 command still running (1 left by a finished agent)",
            "1 command running (1 left by a finished agent)",
        ),
        # A nested agent under a working one is its own agent.
        (
            [_task("ag-1", "subagent"), _task("ag-child", "subagent", parent="ag-1")],
            "2 agents still running",
            "2 agents running",
        ),
        # An agent with a blank id owns nothing: an unowned command stays a command.
        (
            [_task(" ", "subagent"), _task("sh-1", "shell")],
            "1 agent · 1 command still running",
            "1 agent · 1 command running",
        ),
        # An agent waiting on work nobody can name still counts, and says why.
        (
            [_task("ag-wait", "subagent", "waiting"), _task("sh-1", "shell")],
            "1 agent · 1 command still running (1 waiting on its own work)",
            "1 agent · 1 command running (1 waiting on its own work)",
        ),
    ],
)
def test_background_work_counts_each_piece_once(items, label, summary):
    facts = _facts(
        runtime=_runtime(phase="idle", confidence="live"),
        delegation=SessionDelegationFacts(
            state="pending",
            count=len(items),
            items=items,
            observed_at=NOW - timedelta(seconds=5),
            valid_until=NOW + timedelta(minutes=5),
        ),
    )

    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "delegated_work"
    assert facts.presentation.primary.label == label
    assert facts.delegation.summary == summary


def test_a_command_left_by_an_agent_that_already_left_the_list_is_still_its_leftover():
    facts = _facts(
        runtime=_runtime(phase="idle", confidence="live"),
        delegation=SessionDelegationFacts(
            state="pending",
            count=2,
            items=[_task("sh-main", "shell"), _task("sh-left", "shell", parent="ag-gone")],
            recent_items=[_task("ag-gone", "subagent", "completed")],
            observed_at=NOW - timedelta(seconds=5),
            valid_until=NOW + timedelta(minutes=5),
        ),
    )

    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "2 commands still running (1 left by a finished agent)"
    assert facts.delegation.count == 2
    assert facts.delegation.kinds == {"shell": 2}


def test_folded_count_is_what_the_facts_serve():
    facts = _facts(
        runtime=_runtime(phase="idle", confidence="live"),
        delegation=SessionDelegationFacts(
            state="pending",
            count=3,
            kinds={"subagent": 1, "shell": 2},
            items=[_task("sh-main", "shell"), _task("ag-done", "subagent", "waiting"), _task("sh-left", "shell", parent="ag-done")],
            observed_at=NOW - timedelta(seconds=5),
            valid_until=NOW + timedelta(minutes=5),
        ),
    )

    assert facts.delegation.count == 2
    assert facts.delegation.kinds == {"shell": 2}
    assert facts.delegation.summary == "2 commands running (1 left by a finished agent)"


def test_a_console_session_whose_turn_ended_still_says_what_background_work_it_last_saw():
    """A Console run ends with every turn; a stale background report still reads as last observed."""
    from zerg.services.session_state_contract import SessionActivityFacts
    from zerg.services.session_state_contract import SessionRunFacts
    from zerg.services.session_state_contract import assemble_session_state_facts

    base = _facts(runtime=_runtime(phase="idle", confidence="live"))
    report_at = NOW - timedelta(minutes=45)
    facts = assemble_session_state_facts(
        mode="console",
        disposition=base.disposition,
        launch=None,
        run=SessionRunFacts(lifecycle="ended", ended_at=NOW - timedelta(minutes=46), end_reason="completed"),
        activity=SessionActivityFacts(state="unknown"),
        delegation=SessionDelegationFacts(
            state="unknown",
            count=1,
            items=[_task("sh-1", "shell")],
            observed_at=report_at,
            valid_until=report_at + timedelta(minutes=30),
        ),
        control=base.control,
        pending_interaction=None,
        transcript=base.transcript,
        host=base.host,
    )

    assert facts.presentation.primary is not None
    assert facts.presentation.primary.key == "no_recent_activity"
    assert facts.presentation.primary.label == "Last observed: 1 command running"
    assert facts.presentation.primary.observed_at == report_at


def test_a_provider_compacting_its_context_reads_as_compacting_not_thinking():
    """Claude's PreCompact, OMP's auto_compaction_start: a minute or two with no
    output that used to read as a hung "Thinking"."""

    facts = _facts(runtime=_runtime(phase="compacting", source="claude_hook"))

    # Working and steerable exactly as when thinking; only the label differs.
    assert facts.activity.state == "thinking"
    assert facts.activity.raw_kind == "compacting"
    primary = facts.presentation.primary
    assert primary is not None
    assert (primary.key, primary.label, primary.tone) == ("compacting", "Compacting context", "thinking")
    assert primary.observed_at == facts.activity.observed_at
    assert facts.presentation.signal is not None and facts.presentation.signal.state == "working"


@pytest.mark.parametrize("blocks_parent", [True, False])
def test_compacting_names_the_loop_and_background_work_rides_along(blocks_parent):
    delegation = SessionDelegationFacts(
        state="pending",
        count=2,
        kinds={"shell": 2},
        blocks_parent=blocks_parent,
        observed_at=NOW - timedelta(seconds=5),
        valid_until=NOW + timedelta(minutes=2),
    )
    facts = _facts(runtime=_runtime(phase="compacting", source="claude_hook"), delegation=delegation)

    # The loop compacting is not the loop waiting on its workers.
    primary = facts.presentation.primary
    assert primary is not None
    assert primary.key == "compacting"
    assert primary.label == "Compacting context · 2 commands"
    assert primary.main_label == "Compacting context"


def test_compacting_ends_once_transcript_rows_land_after_it():
    """The compaction's own row (or the turn moving on) supersedes the phase
    when the provider's end signal never reached us."""

    from zerg.services.session_state_contract import _primary

    facts = _facts(runtime=_runtime(phase="compacting", source="claude_hook"))
    observed = facts.activity.observed_at
    assert observed is not None

    def primary_with(last_append_at):
        return _primary(
            mode=facts.mode,
            disposition=facts.disposition,
            launch=facts.launch,
            run=facts.run,
            activity=facts.activity,
            delegation=facts.delegation,
            control=facts.control,
            interaction=None,
            transcript=facts.transcript.model_copy(update={"last_append_at": last_append_at}),
        )

    # A row sealed in the same moment (shipping lag) is not the turn moving on.
    assert primary_with(observed + timedelta(seconds=10)).key == "compacting"
    assert primary_with(observed + timedelta(seconds=45)).key == "thinking"


def test_a_helm_compaction_outlives_its_window_while_the_control_lease_is_live():
    lease_until = NOW + timedelta(minutes=5)
    facts = _facts(
        runtime=_runtime(phase="compacting", confidence="stale", source="claude_hook"),
        liveness=_liveness(expires_at=lease_until),
    )

    assert facts.mode == "helm"
    assert facts.activity.state == "thinking"
    assert facts.activity.valid_until == lease_until
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Compacting context"


def test_a_stale_compaction_says_what_was_last_observed():
    # Past its window, with the transcript moved on, so the lease holds nothing.
    facts = _facts(
        runtime=_runtime(phase="compacting", confidence="stale", source="claude_hook"),
        liveness=_liveness(expires_at=NOW + timedelta(minutes=5)),
        last_activity_at=NOW + timedelta(minutes=1),
        now=NOW + timedelta(minutes=1),
    )

    assert facts.activity.state == "unknown"
    assert facts.presentation.primary is not None
    assert facts.presentation.primary.label == "Last observed compacting context"


def test_the_phase_contract_counts_compacting_as_working():
    from zerg.managed_phase_contract import definition_for_raw_phase
    from zerg.managed_phase_contract import working_raw_phases

    assert working_raw_phases() == {"thinking", "running", "compacting"}
    compacting = definition_for_raw_phase("compacting")
    assert compacting is not None
    # Real Claude compactions ran up to 242 s (cube-ws transcripts, 2026-12-10);
    # the window must outlast the longest one with margin.
    assert compacting.freshness_seconds >= 2 * 242
