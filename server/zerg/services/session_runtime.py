"""Runtime event ingestion and materialized runtime state.

This module owns the provider-agnostic runtime reducer used by Timeline.
"""

from __future__ import annotations

import json
import logging
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Any
from typing import Literal
from typing import get_args
from uuid import UUID

from pydantic import BaseModel
from pydantic import Field
from pydantic import model_validator
from sqlalchemy import inspect as sa_inspect
from sqlalchemy.orm import Session
from sqlalchemy.orm.attributes import set_committed_value

from zerg.managed_phase_contract import is_known_raw_phase
from zerg.managed_phase_contract import phase_freshness_seconds
from zerg.managed_phase_contract import raw_phases
from zerg.managed_phase_contract import working_raw_phases
from zerg.metrics import managed_codex_bridge_freshness_total
from zerg.metrics import managed_codex_runtime_observations_total
from zerg.models.agents import AgentSession
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.services.session_live_previews import is_claude_print_live_text_event
from zerg.services.session_live_previews import live_preview_candidate_from_runtime_event
from zerg.services.session_live_previews import upsert_live_session_live_preview
from zerg.services.session_live_previews import upsert_session_live_preview
from zerg.services.session_observations import OBS_KIND_RUNTIME_SIGNAL
from zerg.services.session_observations import decode_observation_payload_json
from zerg.services.session_observations import record_runtime_observation
from zerg.utils.time import normalize_utc

logger = logging.getLogger(__name__)

RuntimeEventKind = Literal[
    "phase_signal",
    "delegation_signal",
    "wake_signal",
    "invocation_closed",
    "progress_signal",
    "terminal_signal",
    "binding_signal",
    "status_assertion",
    "pause_request",
    "pause_resolution",
]
KNOWN_RUNTIME_EVENT_KINDS: frozenset[str] = frozenset(get_args(RuntimeEventKind))
RuntimeEventApplyOutcome = Literal[
    "applied",
    "ignored",
    "protected_session_ended",
    "protected_terminal",
    "stored_live_overlay",
]
_STATELESS_RUNTIME_EVENT_KINDS = frozenset({"delegation_signal", "wake_signal", "invocation_closed"})

# Derived from the managed phase contract, which is also what generates the
# engine's copy. These windows previously lived here, in the engine, and in local
# health, kept aligned by a doc comment that had already gone stale.
#
# `needs_user` is often the provider's normal prompt after a response. Without a
# session-level heartbeat, it must not imply live control all day -- hence its
# ten-minute window in the contract rather than `blocked`'s twenty-four hours.
PHASE_FRESHNESS = {phase: timedelta(seconds=seconds) for phase, seconds in phase_freshness_seconds().items()}
MANAGED_CODEX_FRESHNESS = timedelta(minutes=15)
# Only explicit user/admin closure closes the durable session. Provider exit and
# process loss end the current run; they never change session disposition.
EXPLICIT_CLOSED_TERMINAL_STATES = {"user_closed"}
RUN_END_TERMINAL_STATES = {"session_ended", "process_gone"}
RUN_TERMINAL_STATES = {"run_completed", "run_failed", "run_cancelled"}
UNVERIFIED_TERMINAL_STATES = {"host_expired"}
LIVE_EXECUTION_PHASES = set(working_raw_phases())
ATTENTION_PHASES = {"blocked"}
# Derived, not restated. This set was a hand-maintained copy of the contract and
# had no way to notice when the two diverged.
KNOWN_PHASES = frozenset(raw_phases())
MANAGED_SESSION_LEASE_SOURCE = "engine_attached_lease"
MANAGED_CODEX_RUNTIME_SOURCES = {MANAGED_SESSION_LEASE_SOURCE, "codex_bridge", "codex_bridge_live", "codex_exec"}


def session_input_block_reason(db: Session, session_id: UUID | None) -> str | None:
    """Return the orthogonal disposition/run reason input cannot target this run."""
    if session_id is None:
        return None
    runtime_state = load_runtime_state_map(db, [session_id]).get(str(session_id))
    terminal_state = str(getattr(runtime_state, "terminal_state", "") or "").strip()
    if terminal_state in EXPLICIT_CLOSED_TERMINAL_STATES:
        return "session_closed"
    if terminal_state in RUN_END_TERMINAL_STATES | RUN_TERMINAL_STATES:
        return "run_ended"
    if terminal_state in {"", "finished"} | UNVERIFIED_TERMINAL_STATES:
        return None
    return "run_ended"


def session_is_closed_for_input(db: Session, session_id: UUID | None) -> bool:
    """Compatibility predicate for whether the current run rejects new input."""
    return session_input_block_reason(db, session_id) is not None


def _latest_timestamp(*values: datetime | None) -> datetime | None:
    normalized = [normalize_utc(value) for value in values]
    present = [value for value in normalized if value is not None]
    return max(present) if present else None


def _payload_timestamp(payload: Mapping[str, Any], key: str) -> datetime | None:
    raw = payload.get(key)
    if isinstance(raw, datetime):
        return normalize_utc(raw)
    if not isinstance(raw, str):
        return None
    try:
        return normalize_utc(datetime.fromisoformat(raw.replace("Z", "+00:00")))
    except ValueError:
        return None


def _stale_managed_lease_observed_at(
    event: RuntimeEventIngest,
    latest_phase_signal_at: datetime | None,
) -> datetime | None:
    if latest_phase_signal_at is None:
        return None
    if str(event.source or "").strip() != MANAGED_SESSION_LEASE_SOURCE:
        return None
    lease_observed_at = _payload_timestamp(event.payload or {}, "lease_observed_at") or _payload_timestamp(
        event.payload or {},
        "observed_at",
    )
    if lease_observed_at is None or lease_observed_at >= latest_phase_signal_at:
        return None
    return lease_observed_at


def _managed_lease_refresh_at(event: RuntimeEventIngest, fallback: datetime) -> datetime:
    if str(event.source or "").strip() != MANAGED_SESSION_LEASE_SOURCE:
        return fallback
    return _payload_timestamp(event.payload or {}, "lease_refresh_at") or fallback


def coerce_session_uuid(value: str | UUID | None) -> UUID | None:
    if value is None:
        return None
    if isinstance(value, UUID):
        return value
    try:
        return UUID(str(value))
    except (TypeError, ValueError):
        return None


def runtime_key_for_session(provider: str, session_identifier: str) -> str:
    return f"{(provider or 'unknown').strip() or 'unknown'}:{session_identifier.strip()}"


def phase_freshness_ms(phase: str | None) -> int | None:
    window = PHASE_FRESHNESS.get((phase or "").strip())
    if window is None:
        return None
    return int(window.total_seconds() * 1000)


def _is_managed_codex_runtime_signal(event: RuntimeEventIngest) -> bool:
    provider = (event.provider or "").strip().lower()
    source = (event.source or "").strip().lower()
    return provider == "codex" and source in MANAGED_CODEX_RUNTIME_SOURCES


def _managed_codex_source_label(source: str | None) -> str:
    normalized = (source or "").strip().lower()
    return normalized if normalized in MANAGED_CODEX_RUNTIME_SOURCES else "other"


def _record_managed_codex_runtime_observation(event: RuntimeEventIngest, outcome: str) -> None:
    if not _is_managed_codex_runtime_signal(event):
        return
    managed_codex_runtime_observations_total.labels(
        source=_managed_codex_source_label(event.source),
        kind=event.kind,
        outcome=outcome,
    ).inc()


def _phase_signal_freshness_ms(event: RuntimeEventIngest, phase: str) -> int | None:
    provider = (event.provider or "").strip().lower()
    source = (event.source or "").strip().lower()
    if event.freshness_ms is not None:
        if provider == "codex" and source == "codex_bridge":
            managed_codex_bridge_freshness_total.labels(outcome="explicit_override").inc()
        return event.freshness_ms
    if provider == "codex" and source == "codex_bridge":
        managed_codex_bridge_freshness_total.labels(outcome="managed_budget").inc()
        return int(MANAGED_CODEX_FRESHNESS.total_seconds() * 1000)
    return phase_freshness_ms(phase)


class RuntimeEventIngest(BaseModel):
    runtime_key: str = Field(..., min_length=1, max_length=255)
    session_id: UUID | None = None
    thread_id: UUID | None = None
    run_id: UUID | None = None
    provider: str = Field(..., min_length=1, max_length=64)
    device_id: str | None = Field(None, max_length=255)
    source: str = Field(..., min_length=1, max_length=64)
    kind: str = Field(..., min_length=1, max_length=64)
    phase: str | None = Field(None, max_length=32)
    tool_name: str | None = Field(None, max_length=128)
    occurred_at: datetime
    freshness_ms: int | None = Field(None, ge=0, le=7 * 24 * 60 * 60 * 1000)
    dedupe_key: str = Field(..., min_length=1, max_length=255)
    payload: dict[str, Any] = Field(default_factory=dict)

    @model_validator(mode="after")
    def _reject_uninterpretable_phase_signal(self) -> "RuntimeEventIngest":
        """Refuse a phase_signal whose phase is outside the managed contract.

        Scope is deliberately narrow. A rejected event is dead-lettered by the
        engine's poison isolation, so rejecting on vocabulary is only safe where
        the event is worthless without it and something else supersedes it. A
        phase_signal is exactly that: its entire meaning is the phase, and the
        next one replaces it.

        State-bearing kinds are never rejected here. A terminal_signal carries
        its meaning in the payload -- it legitimately ships `finished`, which the
        contract marks local-health-only -- and losing one is the failure this
        whole effort exists to prevent.
        """
        if self.kind == "phase_signal" and self.phase is not None and not is_known_raw_phase(self.phase):
            raise ValueError(
                f"phase_signal carries a phase outside the managed phase contract: {self.phase!r}. "
                "Adapters must emit a phase from engine/src/managed_phase_contract.rs."
            )
        return self


# Matches RUNTIME_EVENT_BATCH_LIMIT in the machine agent (engine/src/outbox.rs),
# and bound catalogd's session.runtime.apply.v2 frame. The previous 128-event
# apply cap forced a live session backlog through dozens of serial round trips,
# so a terminal signal queued behind it retired the run minutes after session end.
# The body stays far inside the wire cap: 1024 observations is under a megabyte
# against a 48 MB limit.
RUNTIME_EVENT_BATCH_LIMIT = 1024

# Largest runtime batch one catalogd apply accepts. The reducer keeps its bounded
# fact folds inside the single writer transaction, so the wire batch can match
# the machine-agent frame limit without serial status chunks.
CATALOG_RUNTIME_APPLY_LIMIT = RUNTIME_EVENT_BATCH_LIMIT


class RuntimeEventBatchIngest(BaseModel):
    events: list[RuntimeEventIngest] = Field(..., min_length=1, max_length=RUNTIME_EVENT_BATCH_LIMIT)


class RuntimeEventBatchResult(BaseModel):
    accepted: int
    duplicates: int
    updated_runtime_keys: list[str]
    ignored: int = 0


@dataclass(frozen=True)
class SessionRuntimeView:
    signal_tier: str
    runtime_phase: str | None
    phase_started_at: datetime | None
    last_progress_at: datetime | None
    runtime_source: str
    terminal_state: str | None
    terminal_reason: str | None
    terminal_source: str | None
    runtime_version: int
    status: str
    presence_state: str | None
    presence_tool: str | None
    presence_updated_at: datetime | None
    last_live_at: datetime | None
    display_phase: str
    active_tool: str | None
    confidence: str | None
    timeline_anchor_at: datetime
    freshness_expires_at: datetime | None = None


def _confidence_for_state(state: LiveRuntimeState, *, now: datetime) -> str:
    freshness_expires_at = normalize_utc(state.freshness_expires_at)
    if freshness_expires_at is not None and freshness_expires_at > now:
        return "live"
    return "stale"


def _display_phase_for_state(
    *,
    phase: str,
    active_tool: str | None,
    confidence: str,
    terminal_state: str | None,
    status: str,
) -> str:
    if terminal_state is not None or phase == "finished" or status == "completed":
        return "Completed"
    if confidence == "stale" and phase in KNOWN_PHASES:
        return "Inactive"
    if phase == "running":
        return f"Running {active_tool}" if active_tool else "Running"
    if phase == "thinking":
        return "Thinking"
    if phase == "compacting":
        return "Compacting context"
    if phase == "needs_user":
        return "Idle"
    if phase == "blocked":
        return f"Blocked on {active_tool}" if active_tool else "Needs permission"
    if phase == "stalled":
        return "Stalled"
    if phase == "idle":
        return "Idle"
    return "Inactive"


def _status_for_state(
    *,
    phase: str,
    confidence: str,
    terminal_state: str | None,
    ended_at: datetime | None,
) -> str:
    if terminal_state is not None or phase == "finished":
        return "completed"
    if confidence == "live":
        if phase in LIVE_EXECUTION_PHASES:
            return "working"
        if phase in ATTENTION_PHASES:
            return "active"
        return "idle"
    return "idle"


def _signal_tier_for_state(*, phase_source: str, confidence: str | None) -> str:
    if phase_source == "progress":
        return "transcript_progress"
    if phase_source not in {"fallback", ""}:
        return "phase_signal"
    return "none"


def build_runtime_view(
    *,
    state: LiveRuntimeState,
    session: AgentSession,
    now: datetime,
) -> SessionRuntimeView:
    normalized_now = normalize_utc(now) or datetime.now(timezone.utc)
    confidence = _confidence_for_state(state, now=normalized_now)
    runtime_phase = (state.phase or "idle").strip() or "idle"
    terminal_state = (state.terminal_state or "").strip() or None
    terminal_reason = (state.terminal_reason or "").strip() or None
    terminal_source = (state.terminal_source or "").strip() or None
    phase_source = (state.phase_source or "fallback").strip() or "fallback"
    active_tool = (state.active_tool or "").strip() or None
    timeline_anchor_at = normalize_utc(state.timeline_anchor_at) or normalize_utc(session.started_at) or normalized_now
    status = _status_for_state(
        phase=runtime_phase,
        confidence=confidence,
        terminal_state=terminal_state,
        ended_at=normalize_utc(session.ended_at),
    )
    presence_state: str | None = None
    presence_tool: str | None = None
    presence_updated_at = normalize_utc(state.last_runtime_signal_at)
    last_live_at = normalize_utc(state.last_live_at)
    if phase_source == "progress" and terminal_state is None:
        last_live_at = None

    if confidence == "live" and runtime_phase in KNOWN_PHASES:
        presence_state = runtime_phase
        presence_tool = active_tool if runtime_phase in {"running", "blocked"} else None

    exposed_runtime_phase = runtime_phase
    if confidence != "live" and terminal_state is None and runtime_phase != "finished":
        exposed_runtime_phase = ""
    if phase_source == "progress" and terminal_state is None:
        exposed_runtime_phase = ""

    display_phase = _display_phase_for_state(
        phase=runtime_phase,
        active_tool=active_tool,
        confidence=confidence,
        terminal_state=terminal_state,
        status=status,
    )
    if phase_source == "progress" and confidence == "stale" and terminal_state is None:
        display_phase = "Inactive"

    return SessionRuntimeView(
        signal_tier=_signal_tier_for_state(phase_source=phase_source, confidence=confidence),
        runtime_phase=exposed_runtime_phase or None,
        phase_started_at=normalize_utc(state.phase_started_at),
        last_progress_at=normalize_utc(state.last_progress_at),
        runtime_source=phase_source,
        terminal_state=terminal_state,
        terminal_reason=terminal_reason,
        terminal_source=terminal_source,
        runtime_version=int(state.runtime_version or 0),
        status=status,
        presence_state=presence_state,
        presence_tool=presence_tool,
        presence_updated_at=presence_updated_at,
        last_live_at=last_live_at or presence_updated_at,
        display_phase=display_phase,
        active_tool=active_tool,
        confidence=confidence,
        timeline_anchor_at=timeline_anchor_at,
        freshness_expires_at=normalize_utc(state.freshness_expires_at),
    )


def build_fallback_runtime_view(
    *,
    session: AgentSession,
    last_activity_at: datetime | None,
    now: datetime,
) -> SessionRuntimeView:
    normalized_now = normalize_utc(now) or datetime.now(timezone.utc)
    started_at = normalize_utc(session.started_at) or normalized_now
    last_activity = normalize_utc(last_activity_at) or normalize_utc(session.ended_at)
    progress_at = last_activity or started_at

    explicit_terminal = (getattr(session, "terminal_state", None) or "").strip() or None

    timeline_anchor_at = _latest_timestamp(progress_at, started_at) or normalized_now
    last_live_at: datetime | None = None
    confidence: str | None = None

    if explicit_terminal is not None:
        status = "completed"
        runtime_phase = "finished"
        display_phase_input = runtime_phase
        terminal_state: str | None = explicit_terminal
    else:
        status = "idle"
        runtime_phase = None
        display_phase_input = "idle"
        terminal_state = None

    display_phase = (
        _display_phase_for_state(
            phase=display_phase_input,
            active_tool=None,
            confidence=confidence or "stale",
            terminal_state=terminal_state,
            status=status,
        )
        if terminal_state is not None
        else "Inactive"
    )

    return SessionRuntimeView(
        signal_tier="none",
        runtime_phase=runtime_phase,
        phase_started_at=progress_at,
        last_progress_at=progress_at,
        runtime_source="fallback",
        terminal_state=terminal_state,
        terminal_reason=None,
        terminal_source=None,
        runtime_version=0,
        status=status,
        presence_state=None,
        presence_tool=None,
        presence_updated_at=None,
        last_live_at=last_live_at,
        display_phase=display_phase,
        active_tool=None,
        confidence=confidence,
        timeline_anchor_at=timeline_anchor_at,
        freshness_expires_at=None,
    )


def resolve_runtime_overlay(
    session: AgentSession,
    *,
    last_activity_at: datetime | None,
    runtime_state_map: Mapping[str, LiveRuntimeState],
    now: datetime,
) -> SessionRuntimeView:
    """Resolve the canonical runtime overlay, with archive fallback disabled in live mode.

    Runtime state is always the canonical LiveRuntimeState projection.
    """
    session_key = str(session.id)
    runtime_state = runtime_state_map.get(session_key)
    if runtime_state is not None:
        return build_runtime_view(
            state=runtime_state,
            session=session,
            now=now,
        )

    return build_fallback_runtime_view(
        session=session,
        last_activity_at=last_activity_at,
        now=now,
    )


def current_presence_state_for_session(
    db: Session,
    session_id: UUID,
    *,
    session: AgentSession | None = None,
    now: datetime | None = None,
) -> str | None:
    target_session = session or db.query(AgentSession).filter(AgentSession.id == session_id).first()
    if target_session is None:
        return None

    runtime_state_map = load_runtime_state_map(db, [session_id])
    runtime_overlay = resolve_runtime_overlay(
        target_session,
        last_activity_at=target_session.last_activity_at,
        runtime_state_map=runtime_state_map,
        now=now or datetime.now(timezone.utc),
    )
    return runtime_overlay.presence_state


def _load_live_runtime_state_map(session_ids: list[UUID]) -> dict[str, LiveRuntimeState]:
    from zerg.database import live_store_configured
    from zerg.services.catalog_facts import hydrate_catalog_row
    from zerg.services.catalog_facts import session_facts_map

    if not live_store_configured():
        return {}
    facts_by_session = session_facts_map([str(session_id) for session_id in session_ids])
    result: dict[str, LiveRuntimeState] = {}
    for session_id, facts in facts_by_session.items():
        row = hydrate_catalog_row(LiveRuntimeState, facts.get("runtime"))
        if row is not None:
            result[session_id] = row
    return result


def load_runtime_state_map(db: Session, session_ids: list[UUID]) -> dict[str, LiveRuntimeState]:
    if not session_ids:
        return {}
    from zerg.database import live_store_configured

    if live_store_configured():
        return _load_live_runtime_state_map(session_ids)
    session_keys = [str(session_id) for session_id in session_ids]
    rows = db.query(LiveRuntimeState).filter(LiveRuntimeState.session_id.in_(session_keys)).all()
    return {str(row.session_id): row for row in rows if row.session_id is not None}


def _is_bridge_transcript_event(event: RuntimeEventIngest) -> bool:
    payload = event.payload or {}
    codex_live = (
        (event.provider or "").strip().lower() == "codex"
        and (event.source or "").strip().lower() in {"codex_bridge_live", "codex_console_live"}
        and event.kind == "progress_signal"
        and payload.get("progress_kind") in {"bridge_live_transcript_delta", "console_live_tool_item"}
    )
    antigravity_live = (
        (event.provider or "").strip().lower() == "antigravity"
        and (event.source or "").strip().lower() in {"antigravity_acp", "antigravity_print"}
        and event.kind == "progress_signal"
        and payload.get("progress_kind") in {"bridge_live_transcript_delta", "console_live_tool_item"}
    )
    cursor_live = (
        (event.provider or "").strip().lower() == "cursor"
        and (event.source or "").strip().lower() == "cursor_print"
        and event.kind == "progress_signal"
        and payload.get("progress_kind") == "cursor_print_stream"
    )
    opencode_live = (
        (event.provider or "").strip().lower() == "opencode"
        and event.kind == "progress_signal"
        and (
            ((event.source or "").strip().lower() == "opencode_run" and payload.get("progress_kind") == "opencode_run_stream")
            or ((event.source or "").strip().lower() == "opencode_server_bridge" and payload.get("progress_kind") == "opencode_helm_stream")
        )
    )
    return (
        codex_live
        or antigravity_live
        or cursor_live
        or opencode_live
        or _is_pi_print_stream_event(event)
        or _is_omp_print_stream_event(event)
        or is_claude_print_live_text_event(event)
        or _is_omp_helm_stream_event(event)
        or _is_pi_helm_stream_event(event)
        or _is_antigravity_helm_stream_event(event)
        or _is_claude_helm_stream_event(event)
    )


def _is_pi_print_stream_event(event: RuntimeEventIngest) -> bool:
    payload = event.payload or {}
    return (
        (event.provider or "").strip().lower() == "pi"
        and (event.source or "").strip().lower() == "pi_print"
        and event.kind == "progress_signal"
        and payload.get("progress_kind") == "pi_print_stream"
    )


def _is_omp_print_stream_event(event: RuntimeEventIngest) -> bool:
    payload = event.payload or {}
    return (
        (event.provider or "").strip().lower() == "omp"
        and (event.source or "").strip().lower() == "omp_print"
        and event.kind == "progress_signal"
        and payload.get("progress_kind") == "omp_print_stream"
    )


def _is_omp_helm_stream_event(event: RuntimeEventIngest) -> bool:
    payload = event.payload or {}
    return (
        (event.provider or "").strip().lower() == "omp"
        and (event.source or "").strip().lower() == "omp_helm_channel"
        and event.kind == "progress_signal"
        and payload.get("progress_kind") == "omp_helm_stream"
    )


def _is_pi_helm_stream_event(event: RuntimeEventIngest) -> bool:
    payload = event.payload or {}
    return (
        (event.provider or "").strip().lower() == "pi"
        and (event.source or "").strip().lower() == "pi_helm_channel"
        and event.kind == "progress_signal"
        and payload.get("progress_kind") == "pi_helm_stream"
    )


def _is_antigravity_helm_stream_event(event: RuntimeEventIngest) -> bool:
    payload = event.payload or {}
    return (
        (event.provider or "").strip().lower() == "antigravity"
        and (event.source or "").strip().lower() == "antigravity_helm_db"
        and event.kind == "progress_signal"
        and payload.get("progress_kind") == "antigravity_helm_stream"
    )


def _is_claude_helm_stream_event(event: RuntimeEventIngest) -> bool:
    payload = event.payload or {}
    return (
        (event.provider or "").strip().lower() == "claude"
        and (event.source or "").strip().lower() == "claude_helm_channel"
        and event.kind == "progress_signal"
        and payload.get("progress_kind") == "claude_helm_stream"
    )


def _local_runtime_reducer_available(db: Session) -> bool:
    """Return whether this session is bound to a co-located hot runtime store.

    Archive-only engines intentionally do not carry ``live_runtime_state``.
    Runtime observations are still archived there, but reduction belongs to
    the hot catalog lane. Isolated tests may bind both bases to one engine,
    so schema presence is the reliable boundary rather than configuration.
    """
    from sqlalchemy import inspect

    from zerg.database import live_store_configured
    from zerg.models.live_store import LiveRuntimeState

    if live_store_configured():
        return False
    # Inspect the transaction's connection, not the Engine: reflection must not
    # request a second pool slot while this writer already owns the only one.
    return inspect(db.connection()).has_table(LiveRuntimeState.__tablename__)


def ingest_runtime_events(db: Session, events: list[RuntimeEventIngest]) -> RuntimeEventBatchResult:
    """Archive observations and reduce a co-located hot runtime projection.

    Catalogd owns the hot projection whenever the split Live Store is active;
    archive-only engines record observations without querying or writing the
    hot runtime table. Isolated harnesses that intentionally create both
    schemas may use the local reducer.
    """
    from zerg.database import live_store_configured

    reduce_local_runtime = _local_runtime_reducer_available(db)
    accepted = 0
    duplicates = 0
    ignored = 0
    updated_runtime_keys: list[str] = []

    for event in events:
        received_at = datetime.now(timezone.utc)
        bridge_transcript_event = _is_bridge_transcript_event(event)
        observation_result = record_runtime_observation(
            db,
            event,
            received_at=received_at,
            thread_id=event.thread_id,
            load_observation=not bridge_transcript_event,
        )
        if not observation_result.inserted:
            duplicates += 1
            _record_managed_codex_runtime_observation(event, "duplicate")
            continue

        accepted += 1
        if bridge_transcript_event:
            observation_id = f"runtime:{event.source}:{event.dedupe_key}"
            preview_candidate = live_preview_candidate_from_runtime_event(event, observation_id=observation_id)
            if preview_candidate is not None:
                upsert_session_live_preview(db, preview_candidate)
            outcome = "stored_live_overlay"
            _record_managed_codex_runtime_observation(event, outcome)
            if event.runtime_key not in updated_runtime_keys:
                updated_runtime_keys.append(event.runtime_key)
            continue

        if observation_result.observation is None:
            raise RuntimeError("accepted runtime observation was not readable after insert")
        if reduce_local_runtime:
            outcome = reduce_runtime_signal_observation(db, observation_result.observation)
        elif live_store_configured():
            # The catalogd hot lane owns reduction when configured. This
            # archive-facing call only keeps the durable observation.
            outcome = "stored_live_overlay"
        else:
            # A cold-only engine has no hot projection to update. Keep the
            # observation durable without claiming liveness was reduced.
            outcome = "stored_observation"
        _record_managed_codex_runtime_observation(event, outcome)
        if outcome == "ignored":
            ignored += 1
        elif outcome == "applied" and event.runtime_key not in updated_runtime_keys:
            updated_runtime_keys.append(event.runtime_key)
    return RuntimeEventBatchResult(
        accepted=accepted,
        duplicates=duplicates,
        updated_runtime_keys=updated_runtime_keys,
        ignored=ignored,
    )


def ingest_live_runtime_events(db: Session, events: list[RuntimeEventIngest]) -> RuntimeEventBatchResult:
    """Materialize runtime state into the hot Live Store without archive side effects.

    The live lane owns held interactions and live run/control facts, but never
    writes archive observations, pause requests, or notification ledgers.
    """

    from zerg.models.live_store import LiveInteractionRequest
    from zerg.services.live_session_state import touch_live_sessions_from_runtime_events
    from zerg.services.session_pause_requests import expire_live_interaction
    from zerg.services.session_pause_requests import expire_live_interactions_for_terminal
    from zerg.services.session_pause_requests import live_interaction_terminal_reason

    updated_runtime_keys: list[str] = []
    ignored = 0
    for event in events:
        if event.kind not in KNOWN_RUNTIME_EVENT_KINDS:
            logger.debug(
                "Ignored unrecognized runtime observation kind=%s provider=%s session=%s",
                event.kind,
                event.provider,
                event.session_id,
            )
            ignored += 1
            continue
        overlay_stream = _is_pi_print_stream_event(event) or _is_omp_print_stream_event(event) or is_claude_print_live_text_event(event)
        preview_candidate = live_preview_candidate_from_runtime_event(
            event,
            observation_id=f"live:{event.source}:{event.dedupe_key}",
        )
        preview_rejected = preview_candidate is not None and not upsert_live_session_live_preview(db, preview_candidate)
        if overlay_stream:
            # Provider print streams are transcript overlays. Their activity
            # and terminal lifecycle arrive separately; reducing their text as
            # runtime phase evidence would fabricate provider state. An overlay
            # the projection already holds or has moved past is a replay or a
            # straggler, not news, so it wakes no one.
            outcome = "ignored" if preview_rejected else "stored_live_overlay"
        else:
            outcome = _apply_runtime_event(db, event)
        if event.kind == "terminal_signal" and expire_live_interactions_for_terminal(db, event):
            outcome = "applied"
        elif outcome == "applied" and event.kind in {"phase_signal", "progress_signal"}:
            state = db.get(LiveRuntimeState, event.runtime_key)
            if state is not None and state.pending_interaction_id:
                interaction = (
                    db.query(LiveInteractionRequest).filter_by(request_key=state.pending_interaction_id, status="pending").one_or_none()
                )
                reason = live_interaction_terminal_reason(db, interaction) if interaction is not None else None
                if reason is not None:
                    expire_live_interaction(db, interaction, occurred_at=normalize_utc(event.occurred_at), reason=reason)
        if outcome == "ignored":
            ignored += 1
        _record_managed_codex_runtime_observation(event, f"live_{outcome}")
        if outcome in {"applied", "stored_live_overlay"} and event.runtime_key not in updated_runtime_keys:
            updated_runtime_keys.append(event.runtime_key)

    # Runtime signals are liveness evidence for the active-session candidate
    # index; without this, unmanaged/Shadow sessions that never hold a managed
    # lease vanish from the active list when the Live Store is configured.
    touch_live_sessions_from_runtime_events(
        db,
        [e for e in events if e.kind in KNOWN_RUNTIME_EVENT_KINDS and e.kind not in _STATELESS_RUNTIME_EVENT_KINDS],
    )
    return RuntimeEventBatchResult(
        accepted=len(events),
        duplicates=0,
        updated_runtime_keys=updated_runtime_keys,
        ignored=ignored,
    )


def runtime_event_from_observation(observation) -> RuntimeEventIngest | None:
    if observation.kind != OBS_KIND_RUNTIME_SIGNAL:
        return None
    payload = _observation_payload(observation)
    kind = str(payload.get("kind") or "").strip()
    if not kind:
        return None
    return RuntimeEventIngest(
        runtime_key=observation.runtime_key
        or runtime_key_for_session(
            observation.provider,
            str(observation.session_id or "unknown"),
        ),
        session_id=observation.session_id,
        thread_id=observation.thread_id,
        run_id=coerce_session_uuid(payload.get("run_id")),
        provider=observation.provider,
        device_id=observation.device_id,
        source=observation.source,
        kind=kind,
        phase=_optional_payload_str(payload.get("phase")),
        tool_name=_optional_payload_str(payload.get("tool_name")),
        occurred_at=normalize_utc(observation.observed_at) or datetime.now(timezone.utc),
        freshness_ms=_optional_payload_int(payload.get("freshness_ms")),
        dedupe_key=_dedupe_key_from_observation(observation, kind=kind),
        payload=payload.get("payload") if isinstance(payload.get("payload"), dict) else {},
    )


def reduce_runtime_signal_observation(db: Session, observation) -> RuntimeEventApplyOutcome:
    event = runtime_event_from_observation(observation)
    if event is None or event.kind not in KNOWN_RUNTIME_EVENT_KINDS:
        return "ignored"
    if event.kind == "binding_signal":
        # Binding aliases are an idempotent graph side effect, not a
        # runtime-state mutation, so they persist regardless of the reducer
        # outcome. Parity with the catalogd live path, which upserts the
        # provider_session_id alias in LiveCatalogStore.apply_session_runtime.
        _record_binding_signal_alias(db, event)
    return _apply_runtime_event(db, event)


def _record_binding_signal_alias(db: Session, event: RuntimeEventIngest) -> None:
    """Persist the provider-native session id carried by a binding signal."""

    from zerg.services.agents.kernel_writes import ProviderSessionAliasConflict
    from zerg.services.agents.kernel_writes import ensure_primary_thread
    from zerg.services.agents.kernel_writes import record_thread_alias

    if event.session_id is None:
        return
    provider_session_id = str((event.payload or {}).get("provider_session_id") or "").strip()
    source_path = str((event.payload or {}).get("source_path") or "").strip()
    if not provider_session_id and not source_path:
        return
    session = db.get(AgentSession, event.session_id)
    if session is None:
        return
    thread = ensure_primary_thread(db, session)
    if provider_session_id:
        try:
            record_thread_alias(
                db,
                thread=thread,
                provider=event.provider,
                alias_kind="provider_session_id",
                alias_value=provider_session_id,
            )
        except ProviderSessionAliasConflict as exc:
            logger.warning(
                "Provider session binding conflict during runtime binding_signal: "
                "provider=%s provider_session_id=%s existing_thread_id=%s requested_thread_id=%s",
                exc.provider,
                exc.provider_session_id,
                exc.existing_thread_id,
                exc.requested_thread_id,
            )
    if source_path:
        record_thread_alias(
            db,
            thread=thread,
            provider=event.provider,
            alias_kind="source_path",
            alias_value=source_path,
        )


def _observation_payload(observation) -> dict[str, Any]:
    raw = decode_observation_payload_json(observation)
    if not raw:
        return {}
    try:
        value = json.loads(raw)
    except json.JSONDecodeError:
        return {}
    return value if isinstance(value, dict) else {}


def _dedupe_key_from_observation(observation, *, kind: str) -> str:
    payload = _observation_payload(observation)
    dedupe_key = str(payload.get("dedupe_key") or "").strip()
    if dedupe_key:
        return dedupe_key
    source_cursor = str(getattr(observation, "source_cursor", "") or "")
    prefix = f"{kind}:"
    if source_cursor.startswith(prefix) and len(source_cursor) > len(prefix):
        return source_cursor[len(prefix) :]
    observation_id = str(getattr(observation, "observation_id", "") or "")
    source_prefix = f"runtime:{observation.source}:"
    if observation_id.startswith(source_prefix) and len(observation_id) > len(source_prefix):
        return observation_id[len(source_prefix) :]
    raise ValueError(f"runtime_signal observation {observation_id!r} has no reconstructable dedupe key")


def _optional_payload_str(value) -> str | None:
    if value is None:
        return None
    return str(value)


def _optional_payload_int(value) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool):
        return None
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


# What a run's end reason may say for the presentation to call it failed.
FAILED_RUN_END_REASONS = frozenset(
    {
        "failed",
        "run_failed",
        "machine_slept",
        "provider_auth_required",
        "provider_auth_missing",
        "provider_auth_invalid",
        "provider_auth_helper_failed",
        "provider_launch_failed",
        "turn_start_process_gone",
        "turn_start_ambiguous",
        "turn_start_outcome_unknown",
        "adapter_unavailable",
        # A provider-side failure, by class (zerg.services.provider_failure).
        "provider_quota_exceeded",
        "provider_rate_limited",
        "provider_model_unavailable",
        "provider_unavailable",
        "provider_unreachable",
        "provider_crashed",
        "provider_error",
    }
)


# Signals that end a provider on purpose: the terminal closed (HUP), a person
# pressed Ctrl-C (INT), the reader went away (PIPE), or something asked it to
# stop (TERM, which is also how Longhouse stops one).
DELIBERATE_SIGNALS = frozenset({1, 2, 13, 15})
# Exit statuses that end a run without anything going wrong.
CLEAN_EXIT_STATUSES = frozenset({"exit_0"} | {f"exit_{128 + signal}" for signal in DELIBERATE_SIGNALS})


def run_end_is_failure(value: object) -> bool:
    """Whether a run's end (its raw exit status or served end reason) says the provider failed.

    A failure reason, or an exit code nobody asked for. A clean exit, a
    deliberate signal, and an end that names no outcome (`process_gone`,
    `user_closed`) are not.
    """

    text = str(value or "")
    if text in FAILED_RUN_END_REASONS:
        return True
    return text.startswith("exit_") and text not in CLEAN_EXIT_STATUSES


def provider_failure_end_reason(detail: object) -> str | None:
    """The end reason of a run whose provider failed, when its words say how (None when they do not)."""

    from zerg.services.provider_failure import classify_provider_failure
    from zerg.services.provider_failure import failure_code

    cls = classify_provider_failure(detail)
    return failure_code(cls) if cls != "other" else None


def _exit_status_for_terminal(terminal_state: str, payload: Mapping[str, Any]) -> str:
    explicit = _optional_payload_str(payload.get("exit_status"))
    if explicit:
        return explicit[:64]
    if terminal_state == "run_failed":
        # A failed run is a failure whatever the process exit code was (the
        # adapter may have killed a finished provider: `exit_143`). The code
        # alone reads as an ordinary end, with no hint that anything broke.
        reason = _optional_payload_str(payload.get("terminal_reason"))
        if reason in FAILED_RUN_END_REASONS and reason not in {"run_failed", "failed"}:
            return reason
        return provider_failure_end_reason(payload.get("stderr_tail")) or "run_failed"
    exit_code = _optional_payload_int(payload.get("exit_code"))
    if exit_code is not None:
        return f"exit_{exit_code}"[:64]
    return terminal_state[:64]


def _live_run_for_terminal(
    db: Session, *, event: RuntimeEventIngest, state: LiveRuntimeState, occurred_at: datetime
) -> LiveSessionRun | None:
    """Resolve legacy run-less exits without guessing across threads or new runs."""
    session_id = event.session_id or state.session_id
    if session_id is None:
        return None
    query = (
        db.query(LiveSessionRun)
        .join(LiveSessionThread, LiveSessionThread.id == LiveSessionRun.thread_id)
        .filter(
            LiveSessionThread.session_id == str(session_id),
            LiveSessionRun.provider == event.provider,
            LiveSessionRun.started_at <= occurred_at,
        )
    )
    run_id = event.run_id or state.run_id
    if run_id is not None:
        query = query.filter(LiveSessionRun.id == str(run_id))
    elif event.thread_id or state.thread_id:
        query = query.filter(LiveSessionRun.thread_id == str(event.thread_id or state.thread_id))
    else:
        query = query.filter(LiveSessionThread.is_primary == 1)
    candidates = query.order_by(LiveSessionRun.started_at.desc()).limit(2).all()
    if not candidates or (len(candidates) > 1 and candidates[0].started_at == candidates[1].started_at):
        return None
    return candidates[0]


def _apply_run_terminal_event(
    db: Session,
    *,
    event: RuntimeEventIngest,
    state: LiveRuntimeState,
    occurred_at: datetime,
) -> bool:
    run = _live_run_for_terminal(db, event=event, state=state, occurred_at=occurred_at)
    if run is None:
        return False
    if event.session_id is not None:
        owned = (
            db.query(LiveSessionThread.id)
            .filter(LiveSessionThread.id == str(run.thread_id))
            .filter(LiveSessionThread.session_id == str(event.session_id))
            .first()
        )
        if owned is None:
            return False
    terminal_state = str((event.payload or {}).get("terminal_state") or "finished").strip() or "finished"
    run_ended_at = normalize_utc(run.ended_at)
    changed = False
    if run_ended_at is None:
        run.ended_at = occurred_at
        run.exit_status = _exit_status_for_terminal(terminal_state, event.payload or {})
        connection_released_at = occurred_at
        changed = True
    else:
        connection_released_at = run_ended_at
    for conn in (
        db.query(LiveSessionConnection)
        .filter(LiveSessionConnection.run_id == run.id)
        .filter(LiveSessionConnection.state.in_(("attached", "degraded", "detached")))
        .all()
    ):
        changed = True
        conn.state = "ended"
        conn.released_at = connection_released_at
        conn.last_health_at = connection_released_at
        conn.can_send_input = 0
        conn.can_interrupt = 0
        conn.can_terminate = 0
        conn.can_tail_output = 0
        conn.can_resume = 0
    return changed


def _state_snapshot(state: LiveRuntimeState | None) -> tuple[Any, ...] | None:
    if state is None:
        return None
    return (
        state.session_id,
        state.thread_id,
        state.run_id,
        state.provider,
        state.device_id,
        state.phase,
        state.phase_source,
        state.active_tool,
        normalize_utc(state.phase_started_at),
        normalize_utc(state.execution_started_at),
        normalize_utc(state.last_runtime_signal_at),
        normalize_utc(state.last_progress_at),
        normalize_utc(state.last_live_at),
        normalize_utc(state.timeline_anchor_at),
        normalize_utc(state.freshness_expires_at),
        state.terminal_state,
        state.terminal_reason,
        state.terminal_source,
        normalize_utc(state.terminal_at),
    )


def _ensure_state(db: Session, event: RuntimeEventIngest) -> LiveRuntimeState:
    state = db.get(LiveRuntimeState, event.runtime_key)
    if state is not None:
        return state

    occurred_at = normalize_utc(event.occurred_at) or datetime.now(timezone.utc)
    state = LiveRuntimeState(
        runtime_key=event.runtime_key,
        session_id=event.session_id,
        thread_id=event.thread_id,
        run_id=event.run_id,
        provider=event.provider,
        device_id=event.device_id,
        phase=(event.phase or "idle").strip() or "idle",
        phase_source="fallback",
        active_tool=None,
        phase_started_at=occurred_at,
        execution_started_at=occurred_at if (event.phase or "").strip() in LIVE_EXECUTION_PHASES else None,
        last_runtime_signal_at=None,
        last_progress_at=None,
        last_live_at=None,
        timeline_anchor_at=occurred_at,
        freshness_expires_at=None,
        terminal_state=None,
        terminal_reason=None,
        terminal_source=None,
        terminal_at=None,
        runtime_version=0,
    )
    db.add(state)
    db.flush()
    return state


def _phase_reanchors(prev_phase: str | None, next_phase: str) -> bool:
    if prev_phase is None:
        return True
    if next_phase in ATTENTION_PHASES:
        return prev_phase != next_phase
    return prev_phase not in LIVE_EXECUTION_PHASES and next_phase in LIVE_EXECUTION_PHASES


def _apply_runtime_event(db: Session, event: RuntimeEventIngest) -> RuntimeEventApplyOutcome:
    outcome = _reduce_runtime_event(db, event)
    if outcome != "applied":
        _drop_equal_value_writes(db.get(LiveRuntimeState, event.runtime_key))
    return outcome


def _drop_equal_value_writes(state: LiveRuntimeState | None) -> None:
    """Keep a replayed event from counting as a write to the runtime row.

    SQLite hands datetimes back naive while the reducer assigns aware ones, so
    re-assigning the instant a row already holds still reads as a change. The
    resulting UPDATE stamps ``updated_at``, which run liveness reads
    (``LiveRuntimeState.updated_at > lease_floor``): a machine resending a batch
    the Runtime Host already applied would renew liveness it has no new
    evidence for. Restore the committed value wherever the reducer wrote
    back the same instant; a value that really changed is left alone.
    """

    if state is None:
        return
    for attr in sa_inspect(state).attrs:
        history = attr.history
        if not (history.added and history.deleted):
            continue
        before, after = history.deleted[0], history.added[0]
        same = normalize_utc(before) == normalize_utc(after) if isinstance(before, datetime) else before == after
        if same:
            set_committed_value(state, attr.key, before)


def _reduce_runtime_event(db: Session, event: RuntimeEventIngest) -> RuntimeEventApplyOutcome:
    if event.kind not in KNOWN_RUNTIME_EVENT_KINDS:
        logger.warning(
            "Ignored unrecognized runtime observation kind=%s provider=%s session=%s",
            event.kind,
            event.provider,
            event.session_id,
        )
        return "ignored"
    if event.kind in _STATELESS_RUNTIME_EVENT_KINDS:
        # Registry, wake, and close evidence are reduced independently of parent
        # activity. They must not reopen or refresh a completed run.
        return "stored_live_overlay"

    if event.kind in {"pause_request", "pause_resolution"}:
        from zerg.services.session_pause_requests import apply_live_interaction_event

        state = _ensure_state(db, event)
        changed = apply_live_interaction_event(db, event, state)
        db.flush()
        return "applied" if changed else "ignored"

    if event.kind == "status_assertion":
        # The Machine Agent vouching for a state it is *not* restating: the
        # phase, its observed_at, every revision and the phase-ledger watermark
        # stay exactly as they were. Only the lease reads this, which is what
        # lets one short lease mean "the machine is reporting" without inventing
        # a phase or making the projector rebuild on every tick.
        #
        # It renews; it never creates. A session with no runtime state is not
        # one a machine is asserting about, and inventing an idle row for it
        # would put a session on the board that never reported anything.
        if event.session_id is None:
            return "ignored"
        state = db.get(LiveRuntimeState, event.runtime_key)
        if state is None:
            return "ignored"
        existing_terminal_state = str(state.terminal_state or "").strip()
        if existing_terminal_state in RUN_END_TERMINAL_STATES | RUN_TERMINAL_STATES | EXPLICIT_CLOSED_TERMINAL_STATES:
            return "ignored"
        if event.run_id is not None and state.run_id is not None and event.run_id != state.run_id:
            return "ignored"
        occurred_at = normalize_utc(event.occurred_at) or datetime.now(timezone.utc)
        if state.last_asserted_at is not None and normalize_utc(state.last_asserted_at) >= occurred_at:
            # A replay carries the assertion time it was minted with, so it
            # cannot extend anything. Only a strictly newer assertion renews.
            return "ignored"
        state.last_asserted_at = occurred_at
        db.add(state)
        db.flush()
        return "applied"

    if event.kind == "binding_signal":
        # Binding aliases are an idempotent graph side effect, not a run
        # lifecycle transition. Never synthesize a runtime row, never reassign
        # run_id (moving run_id onto a terminated row makes the new run's own
        # phase_signal hit protected_terminal), and never touch terminal state.
        state = db.get(LiveRuntimeState, event.runtime_key)
        if state is None:
            return "ignored"
        changed = False
        if event.session_id is not None and state.session_id is None:
            state.session_id = event.session_id
            changed = True
        if event.thread_id is not None and state.thread_id is None:
            state.thread_id = event.thread_id
            changed = True
        if changed:
            state.runtime_version = int(state.runtime_version or 0) + 1
            db.flush()
            return "applied"
        return "ignored"

    state = _ensure_state(db, event)
    before = _state_snapshot(state)
    occurred_at = normalize_utc(event.occurred_at) or datetime.now(timezone.utc)
    pause_changed = False

    existing_terminal_state = str(state.terminal_state or "").strip()
    incoming_terminal_state = str((event.payload or {}).get("terminal_state") or "").strip()
    current_run_id = state.run_id
    opens_new_run = event.run_id is not None and event.run_id != state.run_id
    incoming_run = None
    superseded_run = False
    run_order_known = False
    terminal_from_prior_run = False
    if event.run_id is not None and event.kind in {"phase_signal", "progress_signal", "terminal_signal"}:
        incoming_run = db.get(LiveSessionRun, str(event.run_id))
        if incoming_run is not None and state.terminal_at is not None:
            # A run cannot have terminated before it started. Self-heals any
            # row whose run_id was moved onto an earlier run's terminal state.
            terminal_from_prior_run = normalize_utc(state.terminal_at) < normalize_utc(incoming_run.started_at)
        if opens_new_run and current_run_id is not None and incoming_run is not None:
            current_run = db.get(LiveSessionRun, str(current_run_id))
            if current_run is not None:
                run_order_known = True
                # A delayed exit can be timestamped after its successor's work.
                # Invocation order, not delivery or exit order, owns the runtime.
                superseded_run = normalize_utc(incoming_run.started_at) <= normalize_utc(current_run.started_at)

    latest_terminal_related_at = _latest_timestamp(
        state.last_runtime_signal_at,
        state.last_progress_at,
        state.terminal_at,
        state.pending_interaction_opened_at if isinstance(state, LiveRuntimeState) else None,
    )
    terminal_is_for_other_run = current_run_id is not None and event.run_id is not None and event.run_id != current_run_id
    terminal_is_older = latest_terminal_related_at is not None and occurred_at < latest_terminal_related_at
    if (
        event.kind == "terminal_signal"
        and incoming_terminal_state not in EXPLICIT_CLOSED_TERMINAL_STATES
        and (
            (terminal_is_for_other_run and (superseded_run if run_order_known else terminal_is_older))
            or (terminal_is_older and (event.run_id is None or current_run_id is None))
        )
    ):
        # An old owner's terminal still ends that exact run, but cannot replace
        # the current runtime or invalidate a later unbound provider request.
        if event.run_id is not None and incoming_terminal_state in RUN_END_TERMINAL_STATES | RUN_TERMINAL_STATES:
            if _apply_run_terminal_event(db, event=event, state=state, occurred_at=occurred_at):
                db.flush()
                return "applied"
        return "ignored"

    if event.kind in {"phase_signal", "progress_signal"}:
        if incoming_run is not None and incoming_run.ended_at is not None:
            return "protected_terminal"
        # Reject before assigning run_id: even an ignored late phase must not
        # silently transfer the pointer's owner or reopen a superseded run.
        if superseded_run or (opens_new_run and terminal_is_older):
            return "ignored"

    if existing_terminal_state in EXPLICIT_CLOSED_TERMINAL_STATES:
        return "protected_session_ended"

    stale_prior_terminal = terminal_from_prior_run and incoming_run is not None and incoming_run.ended_at is None
    if existing_terminal_state in RUN_END_TERMINAL_STATES | RUN_TERMINAL_STATES and not opens_new_run and not stale_prior_terminal:
        # A later transcript/phase signal can arrive after a process exit. It is
        # evidence about the ended run, not proof that the run reopened. New
        # work must identify a new run before it may clear terminal state.
        if event.kind == "terminal_signal" and incoming_terminal_state in RUN_TERMINAL_STATES:
            changed = _apply_run_terminal_event(db, event=event, state=state, occurred_at=occurred_at)
            if changed:
                db.flush()
                return "applied"
            return "protected_terminal"
        if event.kind == "terminal_signal" and incoming_terminal_state in EXPLICIT_CLOSED_TERMINAL_STATES:
            # Explicit session closure is monotonic and may follow a run end.
            pass
        else:
            return "protected_terminal"

    if event.session_id is not None and state.session_id != event.session_id:
        state.session_id = event.session_id
        if event.thread_id is not None:
            state.thread_id = event.thread_id
    elif event.thread_id is not None and state.thread_id != event.thread_id:
        state.thread_id = event.thread_id
    if event.run_id is not None and state.run_id != event.run_id:
        state.run_id = event.run_id
    if event.provider and state.provider != event.provider:
        state.provider = event.provider
    if event.device_id is not None and state.device_id != event.device_id:
        state.device_id = event.device_id

    if event.kind == "phase_signal":
        # Only phase evidence fences a phase. A progress signal counts only
        # while it is what set the phase (it cleared a wait or reopened an ended
        # run). Otherwise it is a preview on its own delivery lane: Claude
        # Helm's closing preview is observed after the Stop hook's idle and
        # often lands first, and fencing on it dropped that idle, so the turn
        # read as running until the next hook (prove run 20261203T193830).
        latest_phase_signal_at = _latest_timestamp(
            state.last_runtime_signal_at,
            state.last_progress_at if state.phase_source == "progress" else None,
            state.terminal_at,
        )
        next_phase = (event.phase or state.phase or "idle").strip() or "idle"
        # Preserve rolling-producer vocabulary exactly. Unknown provider phases
        # project as activity unknown; they must never be rewritten to idle.
        #
        # Preserving them silently is what let Console's `tool` phase go
        # unnoticed: it carried no freshness window, projected to activity
        # `unknown`, and left the axis dark for every Codex Console run. Keep the
        # value, but say so, because an adapter speaking an unknown phase is
        # always a producer bug rather than a session state worth serving.
        if not is_known_raw_phase(next_phase):
            logger.warning(
                "runtime phase_signal outside the managed phase contract: phase=%s provider=%s source=%s session=%s",
                next_phase,
                event.provider,
                event.source,
                event.session_id,
            )
        stale_lease_observed_at = _stale_managed_lease_observed_at(event, latest_phase_signal_at)
        next_active_tool = None
        if next_phase in {"running", "blocked"}:
            # Blocked-with-no-tool means "still blocked on the same tool as
            # last time" — keep the prior active_tool instead of dropping
            # it. Running signals always carry the tool explicitly.
            next_active_tool = event.tool_name or (state.active_tool if next_phase == "blocked" else None)
        if latest_phase_signal_at is not None and occurred_at < latest_phase_signal_at:
            if stale_lease_observed_at is None:
                return "ignored"
            current_phase = (state.phase or "idle").strip() or "idle"
            if next_phase != current_phase:
                return "ignored"
            current_active_tool = state.active_tool if next_phase in {"running", "blocked"} else None
            if (next_active_tool or None) != (current_active_tool or None):
                return "ignored"
            refresh_at = _managed_lease_refresh_at(event, occurred_at)
            freshness_ms = _phase_signal_freshness_ms(event, next_phase)
            state.last_live_at = _latest_timestamp(state.last_live_at, refresh_at)
            state.freshness_expires_at = None
            if freshness_ms is not None:
                state.freshness_expires_at = refresh_at + timedelta(milliseconds=freshness_ms)
            event_source = str(event.source or "").strip()
            if event_source in MANAGED_CODEX_RUNTIME_SOURCES:
                state.phase_source = event_source
            state.terminal_state = None
            state.terminal_reason = None
            state.terminal_source = None
            state.terminal_at = None
            if before != _state_snapshot(state):
                state.runtime_version = int(state.runtime_version or 0) + 1
                db.add(state)
                return "applied"
            return "ignored"
        phase_changed = state.phase != next_phase
        tool_phase = next_phase in {"running", "blocked"}
        active_tool_changed = tool_phase and (state.active_tool or None) != (next_active_tool or None)
        if phase_changed or active_tool_changed:
            if phase_changed and _phase_reanchors(state.phase, next_phase):
                state.timeline_anchor_at = occurred_at
            state.phase_started_at = occurred_at
        previous_phase = (state.phase or "idle").strip() or "idle"
        state.phase = next_phase
        event_source = str(event.source or "").strip()
        state.phase_source = event_source if event_source in MANAGED_CODEX_RUNTIME_SOURCES else "semantic"
        if next_phase in {"running", "blocked"}:
            state.active_tool = next_active_tool
        else:
            state.active_tool = None
        if next_phase in LIVE_EXECUTION_PHASES:
            if previous_phase not in LIVE_EXECUTION_PHASES or state.execution_started_at is None:
                state.execution_started_at = occurred_at
        elif next_phase not in {"idle", "needs_user"}:
            state.execution_started_at = None
        state.last_runtime_signal_at = occurred_at
        freshness_base_at = _managed_lease_refresh_at(event, occurred_at)
        state.last_live_at = _latest_timestamp(occurred_at, freshness_base_at)
        freshness_ms = _phase_signal_freshness_ms(event, next_phase)
        state.freshness_expires_at = None
        if freshness_ms is not None:
            state.freshness_expires_at = freshness_base_at + timedelta(milliseconds=freshness_ms)
        state.terminal_state = None
        state.terminal_reason = None
        state.terminal_source = None
        state.terminal_at = None
        # Event-driven provider phases can close a pending question once the
        # provider continues. Do not replace this with heartbeat-style signals
        # without preserving transcript-derived AskUserQuestion waits.

    elif event.kind == "progress_signal":
        latest_progress_related_at = _latest_timestamp(
            state.last_progress_at,
            state.last_runtime_signal_at,
            state.terminal_at,
        )
        if latest_progress_related_at is not None and occurred_at < latest_progress_related_at:
            return "ignored"
        state.last_progress_at = occurred_at
        state.timeline_anchor_at = occurred_at
        progress_kind = str((event.payload or {}).get("progress_kind") or "").strip()
        if state.terminal_state is None and state.phase in ATTENTION_PHASES and progress_kind == "transcript_append":
            state.phase = "idle"
            state.active_tool = None
            state.freshness_expires_at = None
            state.phase_started_at = occurred_at
            state.phase_source = "progress"
            state.execution_started_at = None
        if state.terminal_state is not None and (
            normalize_utc(state.terminal_at) is None or occurred_at >= normalize_utc(state.terminal_at)
        ):
            state.terminal_state = None
            state.terminal_reason = None
            state.terminal_source = None
            state.terminal_at = None
            state.phase = "idle"
            state.active_tool = None
            state.freshness_expires_at = None
            state.phase_started_at = occurred_at
            state.phase_source = "progress"
            state.execution_started_at = None
        if state.phase_source in {"fallback", "progress"}:
            state.phase_source = "progress"

    elif event.kind == "terminal_signal":
        terminal_state = str((event.payload or {}).get("terminal_state") or "finished").strip() or "finished"
        existing_terminal_state = str(state.terminal_state or "").strip()
        same_run_terminal_replay = (
            terminal_state in RUN_TERMINAL_STATES
            and existing_terminal_state in RUN_TERMINAL_STATES
            and current_run_id is not None
            and (event.run_id is None or event.run_id == current_run_id)
            and not terminal_from_prior_run
        )
        if same_run_terminal_replay:
            return "applied" if _apply_run_terminal_event(db, event=event, state=state, occurred_at=occurred_at) else "ignored"
        terminal_reason = str((event.payload or {}).get("terminal_reason") or "").strip() or None
        if terminal_reason is None and terminal_state in {"process_gone", "host_expired", "user_closed"}:
            terminal_reason = terminal_state
        terminal_source = str((event.payload or {}).get("terminal_source") or event.source or "").strip() or None
        state.phase = "finished"
        state.phase_source = "semantic"
        state.active_tool = None
        state.execution_started_at = None
        state.last_runtime_signal_at = occurred_at
        state.last_live_at = occurred_at
        state.freshness_expires_at = occurred_at
        state.terminal_state = terminal_state
        state.terminal_reason = terminal_reason
        state.terminal_source = terminal_source
        state.terminal_at = occurred_at
        state.timeline_anchor_at = _payload_timestamp(event.payload or {}, "timeline_anchor_at") or occurred_at
        phase_started_at = normalize_utc(state.phase_started_at)
        if phase_started_at is None or phase_started_at < occurred_at:
            state.phase_started_at = occurred_at
        if terminal_state in EXPLICIT_CLOSED_TERMINAL_STATES and event.session_id is not None:
            session = db.query(LiveSessionCatalog).filter(LiveSessionCatalog.session_id == str(event.session_id)).first()
            if session is not None and session.closed_at is None:
                session.closed_at = occurred_at
                session.close_reason = terminal_state
        from zerg.services.session_pause_requests import expire_live_interactions_for_terminal

        pause_changed = expire_live_interactions_for_terminal(db, event) > 0
        if terminal_state in RUN_END_TERMINAL_STATES | RUN_TERMINAL_STATES:
            _apply_run_terminal_event(db, event=event, state=state, occurred_at=occurred_at)

    after = _state_snapshot(state)
    if after != before:
        state.runtime_version = int(state.runtime_version or 0) + 1
        db.flush()
        return "applied"
    if pause_changed:
        db.flush()
        return "applied"
    return "ignored"
