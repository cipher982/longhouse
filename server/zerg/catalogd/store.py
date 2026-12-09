"""Synchronous catalog operations executed on catalogd's dedicated DB thread."""

from __future__ import annotations

import functools
import hashlib
import json
import logging
import math
import os
import time
from collections.abc import Collection
from collections.abc import Iterable
from collections.abc import Mapping
from collections.abc import Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from typing import Any
from uuid import NAMESPACE_URL
from uuid import UUID
from uuid import uuid4
from uuid import uuid5

from sqlalchemy import Connection
from sqlalchemy import DateTime
from sqlalchemy import Engine
from sqlalchemy import Float
from sqlalchemy import MetaData
from sqlalchemy import String
from sqlalchemy import and_
from sqlalchemy import bindparam
from sqlalchemy import case
from sqlalchemy import cast
from sqlalchemy import column
from sqlalchemy import delete
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import text
from sqlalchemy import true
from sqlalchemy import tuple_
from sqlalchemy import union
from sqlalchemy import update
from sqlalchemy.dialects.sqlite import insert as sqlite_insert
from sqlalchemy.exc import DBAPIError
from sqlalchemy.exc import SQLAlchemyError
from sqlalchemy.orm import Session
from sqlalchemy.sql.elements import BindParameter

from zerg.catalogd.fact_reducer import MAX_DELEGATION_VALUE_JSON_BYTES
from zerg.catalogd.fact_reducer import MAX_REDUCER_FACTS
from zerg.catalogd.fact_reducer import MAX_VALUE_JSON_BYTES
from zerg.catalogd.fact_reducer import ReducerFact
from zerg.catalogd.fact_reducer import _advance_commit_seq
from zerg.catalogd.fact_reducer import _current_commit_seq
from zerg.catalogd.fact_reducer import coalesce_renewals
from zerg.catalogd.fact_reducer import read_registry_lifecycle_heads
from zerg.catalogd.fact_reducer import reduce_fact_batch_setwise
from zerg.catalogd.fact_reducer import reducer_facts_from_machine_evidence
from zerg.catalogd.models import FactHead
from zerg.catalogd.models import FactParityDelta
from zerg.catalogd.models import LegacyMigrationSession
from zerg.catalogd.models import MediaObject
from zerg.catalogd.models import ProjectorState
from zerg.catalogd.models import RawObject as LiveRawObject
from zerg.catalogd.models import RenderGeneration
from zerg.catalogd.models import RenderObject
from zerg.catalogd.models import SessionMediaRef
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.models import SessionTombstone as LiveSessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.embedding_space import EMBEDDING_PROJECTOR_ID
from zerg.machine_evidence import MAX_MACHINE_EVIDENCE_BYTES
from zerg.machine_evidence import canonical_evidence_hash
from zerg.machine_evidence import canonical_value_json
from zerg.machine_evidence import machine_evidence_bytes
from zerg.models.live_store import LiveAPNSLiveActivityRegistration
from zerg.models.live_store import LiveArchiveOutbox
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveControlLease
from zerg.models.live_store import LiveDeviceToken
from zerg.models.live_store import LiveHeartbeatStamp
from zerg.models.live_store import LiveInteractionRequest
from zerg.models.live_store import LiveLaunchReadiness
from zerg.models.live_store import LiveMachineControlOperation
from zerg.models.live_store import LiveNotificationClientPresence
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionInputAttachment
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionLivePreview
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.models.live_store import LiveUser
from zerg.provider_contract.internal_sessions import SYNTHETIC_BENCH_PROJECTS
from zerg.provider_contract.session_title import RESUME_SEED_TOKEN
from zerg.provider_contract.session_title import sanitize_timeline_title
from zerg.provider_contract.session_title import sanitize_title
from zerg.provider_contract.session_visibility_policy import SessionVisibilityFacts
from zerg.provider_contract.session_visibility_policy import evaluate_origin_visibility
from zerg.provider_contract.session_visibility_policy import title_origin_eligible_clause
from zerg.services.background_tasks import TASK_NOTICE_READ_LIMIT
from zerg.services.background_tasks import TASK_START_READ_LIMIT
from zerg.storage_v2.contracts import DurableReceipt
from zerg.storage_v2.turn_state import decode_turn_json
from zerg.storage_v2.turn_state import encode_turn_json
from zerg.storage_v2.turn_state import fold_turn_tails

# Log a stage breakdown when one write crosses this. Matched to the hosted hot
# API p95 budget (speed-of-light-database.md) so the log names writes that can
# push a caller past it, rather than narrating ordinary work.
_STAGE_TIMER_SLOW_MS = float(os.getenv("CATALOGD_STAGE_SLOW_MS", "250"))

DEVICE_TOKEN_LIMIT_PER_OWNER = 1_000
SESSION_READ_LIMIT = 100
# search-v2 claims newest sessions first. Sorting every eligible row costs
# ~86 ms per claim at a 40k-session rebuild backlog, held in the single writer;
# walking sessions by ix_sessions_last_activity_at stops at the first eligible
# rows (0.2 ms) but steps over every completed newer session. Walk when the
# backlog is large, sort when it is small (steady state, idle polls).
SEARCH_CLAIM_WALK_BACKLOG = 2_000
# Everything newer than the first row a walk could claim was completed, leased
# or waiting on retry, so the next walk starts there instead of re-stepping
# over the finished head of a rebuild (which made the walk O(completed) per
# claim, ~19k steps and catalogd at 100% midway through a 40k rebuild). New
# activity above the floor, expired leases and retries wait at most this long.
SEARCH_CLAIM_WALK_RESTART_SECONDS = 30.0
MACHINE_ENROLLMENT_LIMIT = 1_000
# Sources one source-resume request may ask about.
SOURCE_RESUME_MAX_SOURCES = 64
MACHINE_HEALTH_LIMIT = 100
# The capability projector consumes only its highest-ranked connection.  The
# ordering below is deliberately identical to that projector, so returning the
# winner preserves semantics while keeping a 100-row page bounded.
SESSION_CONNECTION_LIMIT = 1
SHADOW_STATE_FACT_HEAD_LIMIT = 256
SHADOW_STATE_HEALTH_SAMPLE_LIMIT = 100
SHADOW_STATE_HEALTH_WINDOW = timedelta(minutes=15)
_CONTROL_LEASE_TTL = timedelta(minutes=15)
# How long a dispatched Console turn counts as in flight for page admission
# once its own state stops being touched. Matches the control lease horizon:
# a turn nobody has advanced in fifteen minutes is not current work, and
# `live_console_turns` keeps such rows forever.
_CONSOLE_TURN_FRESHNESS = timedelta(minutes=15)
_TRUTHY_ENV = frozenset({"1", "true", "yes", "on"})
_SHADOW_PARITY_ENV = "LONGHOUSE_SHADOW_PARITY_ENABLED"
_MAX_PARITY_DELTAS = 2_048


def _has_durable_timeline_content(row) -> Any:
    """SQL predicate for content that may enter default history: a message or a call.

    A stored transcript alone is not enough. On 2026-12-04, 1,392 sessions in
    the dogfood History had none: empty files, and Claude's summary-only stubs
    whose one record is a compaction summary of a conversation stored elsewhere.
    """

    return or_(
        row.c.user_messages > 0,
        row.c.assistant_messages > 0,
        row.c.tool_calls > 0,
    )


def _run_bound_activity_is_live(*, session_id, thread_id, observed_at: datetime, prefix: str) -> Any:
    """A run-bound activity head saying the provider loop is thinking or running."""

    run = LiveSessionRun.__table__.alias(f"{prefix}_run")
    thread = LiveSessionThread.__table__.alias(f"{prefix}_thread")
    head = FactHead.__table__.alias(f"{prefix}_activity_head")
    value = head.c.value_json

    active_activity = (
        select(1)
        .select_from(
            run.join(
                thread,
                and_(
                    thread.c.id == run.c.thread_id,
                    thread.c.session_id == session_id,
                    thread.c.branch_kind == "root",
                    thread.c.is_primary == 1,
                ),
            ).join(head, head.c.session_id == session_id)
        )
        .where(
            or_(thread_id.is_(None), run.c.thread_id == thread_id),
            run.c.ended_at.is_(None),
            head.c.family == "activity",
            head.c.valid_until > observed_at,
            func.json_extract(value, "$.authority_class") == "provider_runtime",
            func.json_extract(value, "$.session_id") == session_id,
            func.json_extract(value, "$.run_id") == run.c.id,
            func.json_extract(value, "$.kind").in_(("thinking", "running")),
        )
        .exists()
    )
    return active_activity


def _attached_terminal_is_live(*, session_id, thread_id, observed_at: datetime, prefix: str) -> Any:
    """An exact, fresh control head saying a human terminal is attached."""

    run = LiveSessionRun.__table__.alias(f"{prefix}_run")
    thread = LiveSessionThread.__table__.alias(f"{prefix}_thread")
    control = LiveSessionConnection.__table__.alias(f"{prefix}_control")
    head = FactHead.__table__.alias(f"{prefix}_control_head")
    value = head.c.value_json

    control_valid_until = func.julianday(head.c.observed_at) + (cast(func.json_extract(value, "$.lease_ttl_ms"), Float) / 86_400_000.0)
    attached_terminal = (
        select(1)
        .select_from(
            run.join(
                thread,
                and_(
                    thread.c.id == run.c.thread_id,
                    thread.c.session_id == session_id,
                    thread.c.branch_kind == "root",
                    thread.c.is_primary == 1,
                ),
            )
            .join(control, control.c.run_id == run.c.id)
            .join(head, head.c.session_id == session_id)
        )
        .where(
            or_(thread_id.is_(None), run.c.thread_id == thread_id),
            run.c.ended_at.is_(None),
            control.c.released_at.is_(None),
            control.c.state.notin_(("released", "ended")),
            control.c.adapter_connection_id.is_not(None),
            control.c.lease_generation.is_not(None),
            head.c.family == "control",
            head.c.observed_at.is_not(None),
            control_valid_until > func.julianday(observed_at),
            func.json_extract(value, "$.authority_class") == "provider_control",
            func.json_extract(value, "$.session_id") == session_id,
            func.json_extract(value, "$.run_id") == run.c.id,
            func.json_extract(value, "$.connection_id") == control.c.adapter_connection_id,
            func.json_extract(value, "$.lease_generation") == control.c.lease_generation,
            func.json_extract(value, "$.terminal_attached") == 1,
        )
        .exists()
    )
    return attached_terminal


def _pending_interaction_is_open(*, session_id, observed_at: datetime, prefix: str) -> Any:
    """An unexpired provider interaction nobody has answered.

    Mirrors the canonical pending read the served pending-interaction axis is
    built from (`status = 'pending'`, `expires_at` in the future), so a
    Needs-you row cannot be paged out of the window.
    """

    interaction = LiveInteractionRequest.__table__.alias(f"{prefix}_interaction")
    return (
        select(1)
        .select_from(interaction)
        .where(
            interaction.c.session_id == session_id,
            interaction.c.status == "pending",
            or_(interaction.c.expires_at.is_(None), interaction.c.expires_at > observed_at),
        )
        .exists()
    )


def _delegated_work_is_pending(*, session_id, observed_at: datetime, prefix: str) -> Any:
    """A fresh delegation head reporting background work still in flight."""

    head = FactHead.__table__.alias(f"{prefix}_delegation_head")
    return (
        select(1)
        .select_from(head)
        .where(
            head.c.session_id == session_id,
            head.c.family == "delegation",
            head.c.valid_until > observed_at,
            cast(func.json_extract(head.c.value_json, "$.count"), Float) > 0,
        )
        .exists()
    )


def _console_turn_is_in_flight(*, session_id, observed_at: datetime, prefix: str, fresh_after: Any = None) -> Any:
    """A Console turn dispatched and not yet terminal, and recently touched.

    Console dispatches are open before they carry any activity evidence, so the
    activity branch cannot see them. The gate is the turn's own `updated_at`:
    `live_console_turns` retains stale in-flight rows whose runs never ended
    (105 of them on the dogfood catalog), and admitting those would refill the
    page with the same dead rows this predicate exists to keep out.

    ``fresh_after`` is ``observed_at - _CONSOLE_TURN_FRESHNESS``; a statement
    built once with bound parameters passes it as its own parameter, since a
    bound ``observed_at`` cannot do date arithmetic in Python.
    """

    if fresh_after is None:
        fresh_after = observed_at - _CONSOLE_TURN_FRESHNESS
    turn = LiveConsoleTurn.__table__.alias(f"{prefix}_console_turn")
    return (
        select(1)
        .select_from(turn)
        .where(
            turn.c.session_id == session_id,
            turn.c.state.in_(("queued", "starting", "active", "draining")),
            turn.c.terminal_at.is_(None),
            turn.c.updated_at > fresh_after,
        )
        .exists()
    )


def _empty_human_helm_is_open(
    *,
    session_id,
    thread_id,
    observed_at: datetime,
    possibly_open_ids: Any = None,
) -> Any:
    """Admit an empty human Helm only on canonical current-work evidence.

    Empty shells are not history. A human terminal launch enters the timeline
    only while a run-bound activity head says it is executing or an exact,
    fresh control head says its terminal is attached. The served projector
    still owns the final working-set classification from these same heads.

    These are two of the open predicate's branches, so its superset of
    possibly-open ids, when the caller has read it, prefilters them exactly.
    """

    live = or_(
        _run_bound_activity_is_live(
            session_id=session_id,
            thread_id=thread_id,
            observed_at=observed_at,
            prefix="timeline_empty",
        ),
        _attached_terminal_is_live(
            session_id=session_id,
            thread_id=thread_id,
            observed_at=observed_at,
            prefix="timeline_empty",
        ),
    )
    if possibly_open_ids is None:
        return live
    return and_(session_id.in_(possibly_open_ids), live)


def _empty_human_helm_failed(*, thread_id, prefix: str) -> Any:
    """Whether a run of this empty human Helm ended because its provider failed.

    A provider that crashes or fails before writing its first transcript record
    leaves only the launch shell, and the failure is the one thing to show. The
    shell is the session (same id the transcript would have attached to), so
    admitting it creates nothing a later transcript could duplicate.
    """

    from zerg.services.session_runtime import CLEAN_EXIT_STATUSES
    from zerg.services.session_runtime import FAILED_RUN_END_REASONS

    run = LiveSessionRun.__table__.alias(f"{prefix}_failed_run")
    return (
        select(1)
        .select_from(run)
        .where(
            run.c.thread_id == thread_id,
            run.c.ended_at.is_not(None),
            or_(
                run.c.exit_status.in_(sorted(FAILED_RUN_END_REASONS)),
                and_(run.c.exit_status.like("exit_%"), run.c.exit_status.notin_(sorted(CLEAN_EXIT_STATUSES))),
            ),
        )
        .exists()
    )


def _empty_human_helm_is_shown(
    *,
    session_id,
    thread_id,
    observed_at: datetime,
    possibly_open_ids: Any = None,
    prefix: str,
) -> Any:
    """Admit an empty human Helm while it is open, or once its provider failed.

    Empty shells are not history, except the one whose provider died before
    its first reply: that failure is the session's whole record.
    """

    return or_(
        _empty_human_helm_is_open(
            session_id=session_id,
            thread_id=thread_id,
            observed_at=observed_at,
            possibly_open_ids=possibly_open_ids,
        ),
        _empty_human_helm_failed(thread_id=thread_id, prefix=prefix),
    )


def _sent_console_session_is_shown(*, session_id, prefix: str) -> Any:
    """Admit a Console session from its first message until Done.

    Longhouse created the session and holds the message, so the session exists
    before the provider writes a transcript. OMP writes nothing until its first
    turn ends, which can take minutes. A shell nobody has sent anything to is
    not shown.
    """

    turn = LiveConsoleTurn.__table__.alias(f"{prefix}_sent_console_turn")
    return and_(
        _console_session_is_desk_open(session_id=session_id, prefix=f"{prefix}_sent"),
        select(turn.c.id).where(turn.c.session_id == session_id).exists(),
    )


def _console_session_is_desk_open(*, session_id, prefix: str) -> Any:
    """Console sessions (born or continued via Console) stay in Open until Done covers the latest result."""

    catalog = LiveSessionCatalog.__table__.alias(f"{prefix}_console_desk")
    return (
        select(catalog.c.session_id)
        .where(
            catalog.c.session_id == session_id,
            catalog.c.closed_at.is_(None),
            or_(
                and_(
                    catalog.c.origin_kind == "console",
                    catalog.c.done_at.is_(None),
                ),
                and_(
                    catalog.c.last_console_result_at.is_not(None),
                    or_(
                        catalog.c.done_at.is_(None),
                        catalog.c.last_console_result_at > catalog.c.done_at,
                    ),
                ),
            ),
        )
        .exists()
    )


def _timeline_current_work_is_open(
    *,
    session_id,
    thread_id,
    observed_at: datetime,
    possibly_open_ids: Any = None,
    console_fresh_after: Any = None,
) -> Any:
    """SQL superset of the served `open` working set, for page admission and rank.

    The page window decides which sessions a client is ever told about, and the
    client then ranks what it receives. Both must agree on what a person has
    open right now, and the window may not rank on anything else. Ordering it by
    the newest reducer-head write put a rotating batch of *dead* sessions
    (re-stamped `detached` control heads, hundreds of them) at the top of a
    40-row page, so live sessions were pushed out every second, the client
    deleted every row that left the page, and re-added it on the way back in.

    This is deliberately a *superset* of `_working_set` in
    `zerg.services.session_state_contract`, branch for branch against that
    function: attached terminal, run-bound activity, pending interaction,
    pending delegation, and an in-flight Console turn. Over-inclusion costs a
    page slot and can never mislabel a row — the served projector classifies
    every returned row from the same snapshot and owns `working_set` — while
    under-inclusion would page a genuinely open session out of view.
    """

    # Every branch below is an EXISTS over a driving table (fact heads,
    # interaction requests, Console turns) joined back to this session. The
    # session ids those tables admit under each branch's own-column conditions
    # form an exact superset, so testing membership first changes no answer; it
    # only spares the other tens of thousands of catalog rows five correlated
    # subqueries each. SQLite materializes the non-correlated IN set once per
    # statement. On the dogfood catalog (40k storage sessions, 24k cards) the
    # correlated form cost ~260 ms of a 358 ms timeline read. A caller that
    # reads the set once in its own snapshot passes the ids, sparing the four
    # separate materializations one timeline statement would otherwise run.
    possibly_open = possibly_open_ids if possibly_open_ids is not None else _timeline_possibly_open_session_ids(observed_at=observed_at)
    return and_(
        session_id.in_(possibly_open),
        or_(
            _run_bound_activity_is_live(
                session_id=session_id,
                thread_id=thread_id,
                observed_at=observed_at,
                prefix="timeline_open_activity",
            ),
            _attached_terminal_is_live(
                session_id=session_id,
                thread_id=thread_id,
                observed_at=observed_at,
                prefix="timeline_open_terminal",
            ),
            _pending_interaction_is_open(
                session_id=session_id,
                observed_at=observed_at,
                prefix="timeline_open_interaction",
            ),
            _delegated_work_is_pending(
                session_id=session_id,
                observed_at=observed_at,
                prefix="timeline_open_delegation",
            ),
            _console_turn_is_in_flight(
                session_id=session_id,
                observed_at=observed_at,
                prefix="timeline_open_console",
                fresh_after=console_fresh_after,
            ),
            _console_session_is_desk_open(
                session_id=session_id,
                prefix="timeline_open_console_desk",
            ),
        ),
    )


def _timeline_possibly_open_session_ids(
    *,
    observed_at: datetime,
    session_ids: Sequence[str] | BindParameter | None = None,
    console_fresh_after: Any = None,
) -> Any:
    """Session ids that could satisfy `_timeline_current_work_is_open`.

    One SELECT per branch over that branch's driving table, keeping only the
    conditions on the driving table's own columns. A branch can be true for a
    session only if its driving table has a qualifying row for it, so the union
    is a superset of every branch; the exact predicate still decides within it.
    ``session_ids`` narrows every branch to those sessions, for a read that
    asks about only them (the live stream's per-wake refresh). Both may be
    bound parameters (an expanding one for ``session_ids``), with
    ``console_fresh_after`` then bound too (see ``_console_turn_is_in_flight``).
    """

    if console_fresh_after is None:
        console_fresh_after = observed_at - _CONSOLE_TURN_FRESHNESS

    activity = FactHead.__table__.alias("timeline_possibly_open_activity")
    control = FactHead.__table__.alias("timeline_possibly_open_control")
    delegation = FactHead.__table__.alias("timeline_possibly_open_delegation")
    interaction = LiveInteractionRequest.__table__.alias("timeline_possibly_open_interaction")
    turn = LiveConsoleTurn.__table__.alias("timeline_possibly_open_turn")
    console_desk = LiveSessionCatalog.__table__.alias("timeline_possibly_open_console_desk")
    console_result_desk = LiveSessionCatalog.__table__.alias("timeline_possibly_open_console_result")
    control_valid_until = func.julianday(control.c.observed_at) + (
        cast(func.json_extract(control.c.value_json, "$.lease_ttl_ms"), Float) / 86_400_000.0
    )

    def only(table: Any) -> Any:
        if session_ids is None:
            return true()
        return table.c.session_id.in_(session_ids if isinstance(session_ids, BindParameter) else list(session_ids))

    return union(
        select(activity.c.session_id).where(
            only(activity),
            activity.c.family == "activity",
            activity.c.valid_until > observed_at,
            func.json_extract(activity.c.value_json, "$.authority_class") == "provider_runtime",
            func.json_extract(activity.c.value_json, "$.kind").in_(("thinking", "running")),
        ),
        select(control.c.session_id).where(
            only(control),
            control.c.family == "control",
            control.c.observed_at.is_not(None),
            control_valid_until > func.julianday(observed_at),
            func.json_extract(control.c.value_json, "$.authority_class") == "provider_control",
            func.json_extract(control.c.value_json, "$.terminal_attached") == 1,
        ),
        select(interaction.c.session_id).where(
            only(interaction),
            interaction.c.status == "pending",
            or_(interaction.c.expires_at.is_(None), interaction.c.expires_at > observed_at),
        ),
        select(delegation.c.session_id).where(
            only(delegation),
            delegation.c.family == "delegation",
            delegation.c.valid_until > observed_at,
            cast(func.json_extract(delegation.c.value_json, "$.count"), Float) > 0,
        ),
        select(turn.c.session_id).where(
            only(turn),
            turn.c.state.in_(("queued", "starting", "active", "draining")),
            turn.c.terminal_at.is_(None),
            turn.c.updated_at > console_fresh_after,
        ),
        select(console_desk.c.session_id).where(
            only(console_desk),
            console_desk.c.origin_kind == "console",
            console_desk.c.closed_at.is_(None),
            console_desk.c.done_at.is_(None),
        ),
        select(console_result_desk.c.session_id).where(
            only(console_result_desk),
            console_result_desk.c.last_console_result_at.is_not(None),
            console_result_desk.c.closed_at.is_(None),
            or_(
                console_result_desk.c.done_at.is_(None),
                console_result_desk.c.last_console_result_at > console_result_desk.c.done_at,
            ),
        ),
    )


_MACHINE_ACTIVITY_TOP_PROJECTS = 3


def _activity_utc(value: Any) -> datetime | None:
    if value is None:
        return None
    if isinstance(value, str):
        try:
            value = datetime.fromisoformat(value)
        except ValueError:
            return None
    if not isinstance(value, datetime):
        return None
    return value.replace(tzinfo=UTC) if value.tzinfo is None else value.astimezone(UTC)


def _summarize_machine_activity_rows(
    rows: Any,
    *,
    window_start: datetime,
    utc_offset_minutes: int,
) -> list[dict[str, Any]]:
    """Fold timeline candidates into per-machine activity aggregates.

    Days are the caller's local calendar days (``utc_offset_minutes`` east of
    UTC); only sessions started inside the window count toward ``daily`` and
    ``top_projects``. ``latest`` is the most recent activity among every
    candidate, which includes open and unread work older than the window.
    ``open_session_ids`` are the candidates whose open flag is set, newest
    activity first, read from this one snapshot.
    """

    offset = timedelta(minutes=utc_offset_minutes)
    machines: dict[str, dict[str, Any]] = {}
    for row in rows:
        device_id = str(row["device_id"])
        entry = machines.setdefault(
            device_id,
            {
                "device_id": device_id,
                "sessions_started": 0,
                "daily": {},
                "projects": {},
                "latest": None,
                "latest_at": None,
                "open_candidates": 0,
                "open": [],
            },
        )
        order_at = _activity_utc(row["order_at"])
        session_id = str(row["session_id"])
        if int(row["open_now"] or 0):
            entry["open_candidates"] += 1
            entry["open"].append((order_at or window_start, session_id))
        if order_at is not None and (
            entry["latest_at"] is None
            or order_at > entry["latest_at"]
            or (order_at == entry["latest_at"] and session_id > entry["latest"]["session_id"])
        ):
            entry["latest_at"] = order_at
            entry["latest"] = {
                "session_id": session_id,
                "title": sanitize_timeline_title(row["title"]),
                "project": row["project"],
                "provider": row["provider"],
                "last_activity_at": order_at.isoformat(),
            }
        started_at = _activity_utc(row["started_at"])
        if started_at is None or started_at < window_start:
            continue
        entry["sessions_started"] += 1
        day = (started_at + offset).date().isoformat()
        provider = str(row["provider"] or "unknown")
        by_provider = entry["daily"].setdefault(day, {})
        by_provider[provider] = by_provider.get(provider, 0) + 1
        if row["project"]:
            project = str(row["project"])
            entry["projects"][project] = entry["projects"].get(project, 0) + 1
    result = []
    for device_id in sorted(machines):
        entry = machines[device_id]
        projects = sorted(entry.pop("projects").items(), key=lambda item: (-item[1], item[0]))
        entry.pop("latest_at")
        # Every open candidate is returned, newest first: the flag is a superset
        # of the served working set, so callers project each id before counting
        # a session live. It already requires current evidence (an activity or
        # control lease, a pending interaction, an active Console turn, pending
        # delegated work), so its size is bounded by what is running now, not by
        # history; a cap here would turn an exact count into a silent undercount.
        opened = sorted(entry.pop("open"), key=lambda item: (item[0], item[1]), reverse=True)
        entry["open_session_ids"] = [session_id for _, session_id in opened]
        entry["top_projects"] = [{"project": name, "sessions": count} for name, count in projects[:_MACHINE_ACTIVITY_TOP_PROJECTS]]
        entry["daily"] = [{"date": day, "by_provider": counts} for day, counts in sorted(entry["daily"].items())]
        result.append(entry)
    return result


_MACHINE_HEALTH_HEARTBEAT_FIELDS = frozenset(
    {
        "device_id",
        "received_at",
        "version",
        "last_ship_at",
        "last_ship_attempt_at",
        "last_ship_result",
        "last_ship_latency_ms",
        "last_ship_http_status",
        "spool_pending",
        "spool_dead",
        "parse_errors_1h",
        "ship_attempts_1h",
        "ship_successes_1h",
        "ship_rate_limited_1h",
        "ship_server_errors_1h",
        "ship_payload_rejections_1h",
        "ship_payload_too_large_1h",
        "ship_retryable_client_errors_1h",
        "ship_connect_errors_1h",
        "ship_latency_p50_ms_1h",
        "ship_latency_p95_ms_1h",
        "disk_free_bytes",
        "is_offline",
    }
)
_MACHINE_HEALTH_RAW_FIELDS = frozenset(
    {
        "archive_backlog",
        "history_import",
        "resource_usage",
        "last_ship_error_kind",
        "last_ship_error_message",
        "ship_attempts_10m",
        "ship_successes_10m",
        "ship_rate_limited_10m",
        "ship_server_errors_10m",
        "ship_retryable_client_errors_10m",
        "ship_connect_errors_10m",
        "shipping_progress",
        "storage_v2_outbox",
        "runtime_event_outbox",
        "managed_launch_recovery",
        "update",
    }
)
# This JSON string is encoded again inside the RPC response. A 32 KiB inner
# cap leaves deterministic headroom below the 8 MiB frame even when all 100
# rows contain escape-heavy content that doubles during outer JSON encoding.
_MACHINE_HEALTH_RAW_MAX_BYTES = 32 * 1024
_MACHINE_HEALTH_QUERY_FIELDS = _MACHINE_HEALTH_HEARTBEAT_FIELDS | frozenset({"raw_json"})


# Storage-v2 per-row title retry budget. Shared provider failures (auth,
# timeout, rate limit, or service outage) belong to the
# dependency circuit and do not spend this budget. The cap remains for
# row-specific malformed input or programming errors so one pathological
# session cannot retry forever.
MAX_TITLE_ATTEMPTS = 5
RETRYABLE_TITLE_ROW_ERRORS = frozenset({"empty_model_response"})
TITLE_ROW_TRANSIENT_RETRY_DELAY = timedelta(minutes=5)
TITLE_DEPENDENCY_USE_CASE = "session_title"
TITLE_DEPENDENCY_PROBE_DELAY = timedelta(seconds=60)
TITLE_DEPENDENCY_AVAILABILITY_PROBE_DELAY = timedelta(seconds=5)
TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION = 2
TITLE_BACKLOG_DEGRADED_AFTER = timedelta(minutes=5)


def _title_auth_failure_clause(table):
    """Match only legacy title errors that identify shared credential failure."""

    error = func.lower(func.coalesce(table.c.title_last_error, ""))
    return or_(
        error.like("%401%"),
        error.like("%403%"),
        error.like("%unauthoriz%"),
        error.like("%forbidden%"),
        error.like("%authentication%"),
        error.like("%api key%"),
        error.like("%user not found%"),
    )


def _title_availability_failure_clause(table):
    """Match legacy shared-provider failures written before the circuit grew."""

    error = func.lower(func.coalesce(table.c.title_last_error, ""))
    return or_(
        error.like("%timeout%"),
        error.like("%timed out%"),
        error.like("%rate limit%"),
        error.like("%429%"),
        error.like("%500%"),
        error.like("%502%"),
        error.like("%503%"),
        error.like("%504%"),
        error.like("%temporarily unavailable%"),
        error.like("%connection%"),
    )


def _legacy_title_dependency_failure_clause(table):
    """Terminal debt attributable to a pre-circuit shared provider failure."""

    return and_(
        table.c.title_attempt_count >= MAX_TITLE_ATTEMPTS,
        or_(_title_auth_failure_clause(table), _title_availability_failure_clause(table)),
    )


def _retryable_title_row_failure_clause(table):
    """Row-local model output failures that remain durable obligations."""

    return func.lower(func.coalesce(table.c.title_last_error, "")).in_(RETRYABLE_TITLE_ROW_ERRORS)


def _title_anchor_replaceable_clause(table):
    """Anchors a Longhouse AI title may still write over.

    Empty, a provider-native fallback, or a leaked provider special token
    (`<｜DSML｜tool_calls>`) stored before the title sanitizer rejected them.
    Selection, the dependency claim, and completion must agree on this set, or
    the reconciler re-selects rows the claim then refuses, forever.
    """

    return or_(
        table.c.anchor_title.is_(None),
        table.c.anchor_title == "",
        table.c.anchor_title_source == "provider",
        table.c.anchor_title.like("<｜%"),
        table.c.anchor_title.like("<|%"),
    )


def _title_anchor_replaceable(anchor_title: object, anchor_title_source: object) -> bool:
    anchor = str(anchor_title or "")
    return not anchor or anchor_title_source == "provider" or anchor.startswith(("<｜", "<|"))


def _storage_title_obligation_clause(table):
    """Rows that should eventually receive an AI title."""

    worker_only = (
        select(LiveSessionThread.__table__.c.id)
        .where(
            LiveSessionThread.__table__.c.session_id == table.c.session_id,
            LiveSessionThread.__table__.c.is_primary == 1,
            LiveSessionThread.__table__.c.branch_kind.in_(("subagent", "continuation")),
        )
        .exists()
    )
    return and_(
        table.c.user_messages > 0,
        or_(table.c.provider != "claude", table.c.semantic_projection_version >= 1),
        # A provider-native name is only a fallback: it never blocks the
        # Longhouse AI title, the single title authority. An unanchored row
        # and a provider-sourced anchor both remain obligations; only an
        # anchor the AI itself wrote (or a legacy anchor with no recorded
        # source, already served as "ai") is done.
        _title_anchor_replaceable_clause(table),
        table.c.first_user_message_preview.is_not(None),
        func.length(func.trim(table.c.first_user_message_preview)) > 0,
        ~table.c.first_user_message_preview.contains(RESUME_SEED_TOKEN, autoescape=True),
        ~func.lower(func.coalesce(table.c.project, "")).in_(SYNTHETIC_BENCH_PROJECTS),
        or_(table.c.title_last_error.is_(None), table.c.title_last_error != "no_meaningful_user_text"),
        title_origin_eligible_clause(table),
        ~worker_only,
    )


def _storage_title_candidate_clause(table, *, observed_at: datetime):
    """Due executable subset of the durable title obligation set."""

    return and_(
        _storage_title_obligation_clause(table),
        or_(table.c.title_retry_at.is_(None), table.c.title_retry_at <= observed_at),
        or_(
            table.c.title_attempt_count < MAX_TITLE_ATTEMPTS,
            table.c.title_dependency_incident_id.is_not(None),
            _retryable_title_row_failure_clause(table),
        ),
    )


def _json_launch_result(result: dict[str, Any]) -> dict[str, Any]:
    return {
        **result,
        "session_id": str(result["session_id"]),
    }


def _receipt_error_code(receipt: LiveSessionInputReceipt | None) -> str | None:
    if receipt is None or not receipt.error_json:
        return None
    try:
        payload = json.loads(receipt.error_json)
    except (TypeError, ValueError):
        return None
    code = payload.get("code") if isinstance(payload, dict) else None
    return str(code).strip() or None if code else None


def _console_turn_attachments(turn: LiveConsoleTurn) -> dict[str, Any]:
    """Decode `attachments_json`; an absent or malformed column is no attachments."""
    raw = getattr(turn, "attachments_json", None)
    if not raw:
        return {}
    try:
        decoded = json.loads(raw)
    except (TypeError, ValueError):
        return {}
    return decoded if isinstance(decoded, dict) else {}


def _live_console_turn_dto(
    turn: LiveConsoleTurn,
    *,
    message: str | None = None,
    client_request_id: str | None = None,
    provider_config: str | None = None,
    model: str | None = None,
    resume_session_file: str | None = None,
    error_code: str | None = None,
    reporting_turn_ids: Collection[str] = (),
) -> dict[str, Any]:
    config = _decode_json_object(provider_config)
    config.pop("model", None)
    # Console always uses its own bypass posture (engine/src/console_permission.rs);
    # strip any Helm permission_mode here instead of mutating thread.provider_config_json.
    config.pop("permission_mode", None)
    if model is not None:
        config["model"] = model
    return {
        "turn_id": turn.id,
        "session_id": turn.session_id,
        "thread_id": turn.thread_id,
        "run_id": turn.run_id,
        "receipt_id": turn.receipt_id,
        "state": turn.state,
        "report_id": turn.report_id,
        "attachments": _console_turn_attachments(turn).get("refs") or [],
        "provider": turn.provider,
        "device_id": turn.device_id,
        "cwd": turn.cwd,
        "message": message,
        "client_request_id": client_request_id,
        "origin": str(getattr(turn, "origin", None) or "user"),
        "wake_id": getattr(turn, "wake_id", None),
        "invocation_id": getattr(turn, "invocation_id", None),
        "provider_config": config,
        "resume_provider_thread_id": turn.resume_provider_thread_id,
        "resume_session_file": resume_session_file,
        "fork_from_provider_thread_id": turn.fork_from_provider_thread_id,
        "fork_from_session_id": turn.fork_from_session_id,
        # Only emit the continuation prompt prefix while the turn still needs
        # dispatch/replay; once active or terminal, avoid carrying KB-scale
        # briefs on every subsequent turn-state read.
        "provider_prompt_prefix": (turn.provider_prompt_prefix if turn.state in {"queued", "starting"} else None),
        "error_code": error_code,
        "error": turn.error,
        # Reconciliation uses updated_at as the start time of the current
        # state. Keep both timestamps so a queued turn can wait in FIFO
        # without consuming the starting-state TTL.
        "created_at": _encode_datetime(turn.created_at),
        "updated_at": _encode_datetime(turn.updated_at),
        # An idempotent replay returns this row unchanged; the caller must not
        # present an old nonterminal turn as current work. Replays pass the
        # reporting evidence so they agree with the receipt reads.
        "is_fresh": _console_turn_state_is_fresh(turn, reporting_turn_ids=reporting_turn_ids),
    }


def _live_thread_source_path(orm: Session, *, thread_id: str, provider: str) -> str | None:
    row = (
        orm.query(LiveSessionThreadAlias.alias_value)
        .filter(
            LiveSessionThreadAlias.thread_id == str(thread_id),
            LiveSessionThreadAlias.provider == str(provider),
            LiveSessionThreadAlias.alias_kind == "source_path",
        )
        .order_by(
            LiveSessionThreadAlias.last_seen_at.desc(),
            LiveSessionThreadAlias.first_seen_at.desc(),
            LiveSessionThreadAlias.id.desc(),
        )
        .first()
    )
    return str(row[0]).strip() if row and str(row[0] or "").strip() else None


CONSOLE_TURN_TERMINAL_STATES = frozenset({"completed", "failed", "cancelled"})
# A provider adapter's terminal_signal is the Console turn's result. The same
# mapping used to live in the runtime HTTP route, which settled the turn in a
# second catalog call after the runtime batch had already ended the run.
CONSOLE_TURN_OUTCOME_BY_RUN_TERMINAL = {
    "run_completed": "completed",
    "run_failed": "failed",
    "run_cancelled": "cancelled",
}


def _console_turn_dispatch_dto(orm: Session, turn: LiveConsoleTurn) -> dict[str, Any]:
    receipt = orm.get(LiveSessionInputReceipt, turn.receipt_id)
    thread = orm.get(LiveSessionThread, turn.thread_id)
    return _live_console_turn_dto(
        turn,
        message=receipt.text if receipt is not None else None,
        client_request_id=receipt.client_request_id if receipt is not None else None,
        provider_config=thread.provider_config_json if thread is not None else None,
        model=turn.model,
        error_code=_receipt_error_code(receipt),
        resume_session_file=(_live_thread_source_path(orm, thread_id=thread.id, provider=turn.provider) if thread is not None else None),
    )


def _starting_console_turn_dto(orm: Session, *, thread_id: str) -> dict[str, Any] | None:
    """Return the thread's durable `starting` owner, for exact-replay redispatch.

    A process can die after a terminal transition claimed the next turn but
    before its machine command was sent. Its run_id is also the idempotent
    machine command_id, so returning it on replay is safe.
    """

    starting = (
        orm.query(LiveConsoleTurn)
        .filter(LiveConsoleTurn.thread_id == thread_id, LiveConsoleTurn.state == "starting")
        .order_by(LiveConsoleTurn.created_at.asc(), LiveConsoleTurn.id.asc())
        .first()
    )
    return _console_turn_dispatch_dto(orm, starting) if starting is not None else None


def _create_console_turn_rows(
    orm: Session,
    *,
    session: LiveSessionCatalog,
    thread: LiveSessionThread,
    owner_id: int,
    message: str,
    client_request_id: str | None,
    created_at: datetime,
    origin: str = "user",
    wake_id: str | None = None,
    invocation_id: str | None = None,
    report_id: str | None = None,
    attachments_json: str | None = None,
    model: str | None = None,
    receipt_id: str | None = None,
    intent: str = "auto",
) -> tuple[LiveConsoleTurn, LiveSessionInputReceipt, str | None]:
    """Create a receipt and its FIFO turn, claiming it if the thread is idle."""

    resume_alias = (
        orm.query(LiveSessionThreadAlias)
        .filter(
            LiveSessionThreadAlias.thread_id == thread.id,
            LiveSessionThreadAlias.provider == session.provider,
            LiveSessionThreadAlias.alias_kind == "provider_session_id",
        )
        .order_by(
            LiveSessionThreadAlias.last_seen_at.desc(),
            LiveSessionThreadAlias.first_seen_at.desc(),
            LiveSessionThreadAlias.id.desc(),
        )
        .first()
    )
    source_path = _live_thread_source_path(orm, thread_id=thread.id, provider=session.provider)
    carry_fork_provider_thread_id: str | None = None
    carry_fork_session_id: str | None = None
    carry_prompt_prefix: str | None = None
    if resume_alias is None and str(getattr(thread, "branch_kind", "") or "") == "continuation":
        # Carry fork/brief parameters onto a retry turn ONLY when every prior
        # turn on this continuation thread ended in failed/cancelled (never
        # when any prior turn is active or already completed, even if a
        # provider_session_id alias arrives slightly late).
        prior_turns = (
            orm.query(LiveConsoleTurn)
            .filter(LiveConsoleTurn.thread_id == thread.id)
            .order_by(LiveConsoleTurn.created_at.desc(), LiveConsoleTurn.id.desc())
            .all()
        )
        if prior_turns and all(str(getattr(t, "state", "") or "") in {"failed", "cancelled"} for t in prior_turns):
            prior_turn = prior_turns[0]
            carry_fork_provider_thread_id = prior_turn.fork_from_provider_thread_id
            carry_fork_session_id = prior_turn.fork_from_session_id
            carry_prompt_prefix = prior_turn.provider_prompt_prefix
    receipt_id = receipt_id or str(uuid4())
    now = _as_aware_utc(created_at) or datetime.now(UTC)
    receipt = LiveSessionInputReceipt(
        id=receipt_id,
        owner_id=owner_id,
        session_id=session.session_id,
        thread_id=thread.id,
        provider=session.provider,
        device_id=thread.device_id,
        origin=origin,
        client_request_id=client_request_id,
        intent=intent,
        status="queued",
        text=message,
        created_at=now,
        updated_at=now,
    )
    turn = LiveConsoleTurn(
        id=str(uuid4()),
        session_id=session.session_id,
        thread_id=thread.id,
        receipt_id=receipt_id,
        origin=origin,
        wake_id=wake_id,
        invocation_id=invocation_id,
        state="queued",
        report_id=report_id,
        attachments_json=attachments_json,
        provider=session.provider,
        device_id=thread.device_id,
        cwd=thread.cwd,
        model=model,
        resume_provider_thread_id=resume_alias.alias_value if resume_alias is not None else None,
        fork_from_provider_thread_id=carry_fork_provider_thread_id,
        fork_from_session_id=carry_fork_session_id,
        provider_prompt_prefix=carry_prompt_prefix,
        created_at=now,
        updated_at=now,
    )
    orm.add_all([receipt, turn])
    owner = (
        orm.query(LiveConsoleTurn.id)
        .filter(
            LiveConsoleTurn.thread_id == thread.id,
            LiveConsoleTurn.state.in_(("starting", "active", "draining")),
        )
        .first()
    )
    if owner is None:
        run_id = str(uuid4())
        turn.run_id = run_id
        turn.state = "starting"
        receipt.status = "delivering"
        receipt.delivery_request_id = run_id
        orm.add(
            LiveSessionRun(
                id=run_id,
                thread_id=thread.id,
                provider=session.provider,
                host_id=thread.device_id,
                cwd=thread.cwd,
                launch_origin="console_turn",
                started_at=now,
            )
        )
    return turn, receipt, source_path


_WAKE_TRIGGER_LABELS = {
    "monitor_event": "Monitor event",
    "task_completed": "Background task finished",
    "subagent_result": "Background agent finished",
    "scheduled": "Scheduled wake-up",
}


def _wake_trigger_summary(trigger: Mapping[str, Any]) -> str:
    label = _WAKE_TRIGGER_LABELS.get(str(trigger.get("kind") or "").strip(), "Background work update")
    summary = str(trigger.get("summary") or "").strip()
    if not summary:
        task_ids = trigger.get("task_ids")
        if isinstance(task_ids, list):
            summary = ", ".join(str(task_id).strip() for task_id in task_ids[:8] if str(task_id).strip())
    if not summary:
        return label
    return f"{label}: {summary[:512]}"


def _enqueue_console_wake_turn(orm: Session, event: Any, *, observed_at: datetime) -> dict[str, Any] | None:
    """Turn one provider wake into the same durable receipt/FIFO used by user input."""

    payload = event.payload if isinstance(event.payload, Mapping) else {}
    wake_id = str(payload.get("wake_id") or "").strip()
    invocation_id = str(payload.get("invocation_id") or "").strip()
    provider_thread_id = str(payload.get("provider_thread_id") or "").strip()
    session_id = str(event.session_id or "")
    reason = None
    if not wake_id or len(wake_id) > 249 or not invocation_id or len(invocation_id) > 255:
        reason = "invalid_wake_identity"
    elif not provider_thread_id or len(provider_thread_id) > 1024:
        reason = "provider_thread_missing"
    session = orm.get(LiveSessionCatalog, session_id) if session_id else None
    if reason is None and session is None:
        reason = "session_not_console"
    thread = orm.get(LiveSessionThread, str(session.primary_thread_id)) if session is not None and session.primary_thread_id else None
    if reason is None and (
        thread is None
        or event.thread_id is None
        or str(thread.id) != str(event.thread_id)
        or str(thread.id) != str(session.primary_thread_id)
    ):
        reason = "console_thread_missing_or_mismatched"
    if reason is None and str(session.origin_kind or "").strip().lower() != "console":
        latest_run_for_wake = (
            orm.query(LiveSessionRun)
            .filter(LiveSessionRun.thread_id == str(thread.id))
            .order_by(
                LiveSessionRun.ended_at.is_(None).desc(),
                LiveSessionRun.started_at.desc(),
                LiveSessionRun.ended_at.desc(),
                LiveSessionRun.id.desc(),
            )
            .first()
        )
        if latest_run_for_wake is None or str(latest_run_for_wake.launch_origin or "") != "console_turn":
            reason = "session_not_console"
    provider = str(event.provider or "").strip().lower()
    if reason is None and (
        provider != str(session.provider or "").strip().lower()
        or (event.device_id is not None and str(event.device_id) != str(thread.device_id))
    ):
        reason = "provider_or_device_mismatch"
    alias = None
    if reason is None:
        alias = (
            orm.query(LiveSessionThreadAlias)
            .filter(
                LiveSessionThreadAlias.provider == provider,
                LiveSessionThreadAlias.alias_kind == "provider_session_id",
                LiveSessionThreadAlias.alias_value == provider_thread_id,
            )
            .one_or_none()
        )
        if alias is None or str(alias.thread_id) != str(thread.id):
            reason = "provider_thread_mismatch"
    if reason is not None:
        logging.getLogger(__name__).warning(
            "Ignoring Console wake signal reason=%s session=%s thread=%s provider=%s wake_id=%s",
            reason,
            session_id or None,
            event.thread_id,
            event.provider,
            wake_id or None,
        )
        return None
    assert session is not None and thread is not None

    owner_key = CatalogStore._resolve_session_owner_id(orm.connection(), session_id=session_id)
    try:
        owner_id = int(owner_key) if owner_key is not None else None
    except (TypeError, ValueError):
        owner_id = None
    if owner_id is None or not CatalogStore._session_explicitly_belongs_to_owner(
        orm.connection(),
        session_id=session_id,
        owner_id=owner_id,
    ):
        logging.getLogger(__name__).warning(
            "Ignoring Console wake signal reason=owner_missing session=%s wake_id=%s",
            session_id,
            wake_id,
        )
        return None
    client_request_id = f"wake:{wake_id}"
    existing_receipt = (
        orm.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.owner_id == owner_id,
            LiveSessionInputReceipt.session_id == session_id,
            LiveSessionInputReceipt.client_request_id == client_request_id,
        )
        .one_or_none()
    )
    if existing_receipt is not None:
        return None
    active_turn = (
        orm.query(LiveConsoleTurn.id)
        .filter(
            LiveConsoleTurn.thread_id == thread.id,
            LiveConsoleTurn.state.in_(("starting", "active", "draining")),
        )
        .first()
    )
    active_helm_run = (
        orm.query(LiveSessionRun.id)
        .filter(
            LiveSessionRun.thread_id == thread.id,
            LiveSessionRun.ended_at.is_(None),
            LiveSessionRun.launch_origin != "console_turn",
        )
        .first()
    )
    pending_helm_launch = (
        orm.query(LiveSessionLaunchAttempt.id)
        .filter(
            LiveSessionLaunchAttempt.session_id == session_id,
            LiveSessionLaunchAttempt.execution_lifetime == "live_control",
            LiveSessionLaunchAttempt.state.in_(("pending", "dispatched")),
            or_(
                LiveSessionLaunchAttempt.expires_at.is_(None),
                LiveSessionLaunchAttempt.expires_at > observed_at,
            ),
        )
        .first()
    )
    execution_owner = (
        orm.query(LiveSessionRun.id)
        .join(LiveSessionConnection, LiveSessionConnection.run_id == LiveSessionRun.id)
        .filter(
            LiveSessionRun.thread_id == thread.id,
            LiveSessionRun.ended_at.is_(None),
            LiveSessionConnection.acquisition_kind.in_(("spawned_control", "adopted_control")),
            LiveSessionConnection.released_at.is_(None),
        )
        .first()
    )
    if (active_helm_run is not None or pending_helm_launch is not None or execution_owner is not None) and active_turn is None:
        logging.getLogger(__name__).warning(
            "Ignoring Console wake signal reason=execution_owner_conflict session=%s wake_id=%s",
            session_id,
            wake_id,
        )
        return None
    trigger = payload.get("trigger") if isinstance(payload.get("trigger"), Mapping) else {}
    turn, receipt, source_path = _create_console_turn_rows(
        orm,
        session=session,
        thread=thread,
        owner_id=owner_id,
        message=_wake_trigger_summary(trigger),
        client_request_id=client_request_id,
        created_at=_as_aware_utc(event.occurred_at) or observed_at,
        origin="wake",
        wake_id=wake_id,
        invocation_id=invocation_id,
    )
    return (
        {
            "owner_id": owner_id,
            "turn": _live_console_turn_dto(
                turn,
                message=receipt.text,
                client_request_id=receipt.client_request_id,
                provider_config=thread.provider_config_json,
                model=turn.model,
                resume_session_file=source_path,
            ),
        }
        if turn.state == "starting"
        else None
    )


# What a close proved about the invocation's processes (the engine's
# `InvocationCleanup`). Closing provider input closes the invocation; whether its
# processes are gone is a separate fact, so the notice says when they may not be.
# Nothing reaps them later: the managed-process janitor only reports.
INVOCATION_CLEANUP_NOTICES = {
    "complete": None,
    "survivors": "Some processes didn't exit and may still be running.",
    "unverified": "Longhouse couldn't confirm all its processes exited, and left any that remain alone.",
}


def _invocation_close_notice(reason: str, stopped: list[Mapping[str, Any]], cleanup: str | None = None) -> str:
    descriptions = [
        str(item.get("description") or item.get("kind") or item.get("id") or "background work").strip()[:512] for item in stopped
    ]
    count = len(stopped)
    task_noun = "background task" if count == 1 else "background tasks"
    summary = "; ".join(descriptions)
    if reason == "machine_agent_restart":
        notice = f"Longhouse restarted; {count} {task_noun} stopped: {summary}"
    else:
        notice = f"Stopped {count} {task_noun}: {summary}"
    cleanup_line = INVOCATION_CLEANUP_NOTICES.get(cleanup or "")
    if cleanup_line:
        notice = f"{notice if notice.endswith('.') else notice + '.'} {cleanup_line}"
    return notice


def _record_console_invocation_closed_notice(orm: Session, event: Any, *, observed_at: datetime) -> None:
    payload = event.payload if isinstance(event.payload, Mapping) else {}
    invocation_id = str(payload.get("invocation_id") or "").strip()
    reason = str(payload.get("reason") or "").strip()
    raw_stopped = payload.get("stopped")
    # Absent from engines before the cleanup outcome existed; an unknown value
    # adds no line rather than dropping the notice.
    cleanup = str(payload.get("cleanup") or "").strip() or None
    session_id = str(event.session_id or "")
    if (
        not invocation_id
        or len(invocation_id) > 249
        or reason not in {"user_stop", "machine_agent_restart"}
        or not isinstance(raw_stopped, list)
        or not raw_stopped
        or len(raw_stopped) > 256
        or any(not isinstance(item, Mapping) for item in raw_stopped)
        or str(event.dedupe_key or "") != f"close:{invocation_id}"
        or event.run_id is None
        or event.thread_id is None
        or event.device_id is None
    ):
        return
    stopped = [item for item in raw_stopped if isinstance(item, Mapping)]
    if len(stopped) != len(raw_stopped):
        return
    session = orm.get(LiveSessionCatalog, session_id) if session_id else None
    if session is None or session.closed_at is not None or str(session.primary_thread_id or "") != str(event.thread_id):
        return
    if str(session.origin_kind or "").strip().lower() != "console":
        run_for_notice = orm.get(LiveSessionRun, str(event.run_id))
        if run_for_notice is None or str(run_for_notice.launch_origin or "") != "console_turn":
            return
    thread = orm.get(LiveSessionThread, str(event.thread_id))
    provider = str(event.provider or "").strip().lower()
    if (
        thread is None
        or str(thread.session_id) != session_id
        or str(thread.device_id or "") != str(event.device_id)
        or provider not in {"claude", "codex", "omp"}
        or provider != str(session.provider or "").strip().lower()
    ):
        return
    owner_key = CatalogStore._resolve_session_owner_id(orm.connection(), session_id=session_id)
    try:
        owner_id = int(owner_key) if owner_key is not None else None
    except (TypeError, ValueError):
        owner_id = None
    if owner_id is None or not CatalogStore._session_explicitly_belongs_to_owner(
        orm.connection(),
        session_id=session_id,
        owner_id=owner_id,
    ):
        return

    client_request_id = f"close:{invocation_id}"
    existing = (
        orm.query(LiveSessionInputReceipt.id)
        .filter(
            LiveSessionInputReceipt.owner_id == owner_id,
            LiveSessionInputReceipt.session_id == session_id,
            LiveSessionInputReceipt.client_request_id == client_request_id,
        )
        .first()
    )
    if existing is not None:
        return

    run_id = str(event.run_id)
    latest_run = (
        orm.query(LiveSessionRun)
        .filter(LiveSessionRun.thread_id == str(event.thread_id))
        .order_by(
            LiveSessionRun.ended_at.is_(None).desc(),
            LiveSessionRun.started_at.desc(),
            LiveSessionRun.ended_at.desc(),
            LiveSessionRun.id.desc(),
        )
        .first()
    )
    if latest_run is None or str(latest_run.id) != run_id or latest_run.ended_at is None:
        return
    turn = (
        orm.query(LiveConsoleTurn)
        .filter(
            LiveConsoleTurn.session_id == session_id,
            LiveConsoleTurn.thread_id == str(event.thread_id),
            LiveConsoleTurn.run_id == run_id,
        )
        .one_or_none()
    )
    if turn is None or turn.state not in CONSOLE_TURN_TERMINAL_STATES:
        return

    occurred_at = _as_aware_utc(event.occurred_at) or observed_at
    orm.add(
        LiveSessionInputReceipt(
            id=str(uuid4()),
            owner_id=owner_id,
            session_id=session_id,
            thread_id=str(event.thread_id),
            provider=provider,
            device_id=str(event.device_id),
            origin="longhouse",
            client_request_id=client_request_id,
            intent="auto",
            status="delivered",
            text=_invocation_close_notice(reason, stopped, cleanup),
            created_at=occurred_at,
            updated_at=occurred_at,
        )
    )


def _settle_console_turn(
    orm: Session,
    turn: LiveConsoleTurn,
    receipt: LiveSessionInputReceipt | None,
    *,
    next_state: str,
    error: str | None,
    error_code: str | None,
    now: datetime,
) -> dict[str, Any] | None:
    """Write one Console turn transition and everything that derives from it.

    For a terminal state this is the single place the turn result, the session's
    unread stamp, the run's end, the released control connections and the next
    FIFO claim are written, inside the caller's transaction. Returns the claimed
    next turn, if any, for the caller to dispatch.
    """

    turn.state = next_state
    turn.updated_at = now
    turn.error = error
    if receipt is not None:
        # A Stop after the provider took the input leaves it delivered: the
        # receipt describes delivery, the turn describes the outcome. Only an
        # input cancelled before delivery (still queued/starting) is cancelled.
        stopped_after_delivery = next_state == "cancelled" and receipt.status == "delivered"
        if next_state in {"active", "completed"}:
            receipt.status = "delivered"
        elif next_state == "failed":
            receipt.status = "failed"
        elif next_state == "cancelled" and not stopped_after_delivery:
            receipt.status = "cancelled"
        receipt.error_json = (
            json.dumps({"code": error_code, "message": error}, sort_keys=True, separators=(",", ":"))
            if error and not stopped_after_delivery
            else None
        )
        receipt.updated_at = now
    if next_state not in CONSOLE_TURN_TERMINAL_STATES:
        return None
    turn.terminal_at = now
    # Console unread acknowledgement: denormalize the terminal result onto the
    # catalog row so unread derives from two session-row columns (spec:
    # console-unread-acknowledgement.md).
    catalog_row = orm.get(LiveSessionCatalog, turn.session_id)
    if catalog_row is not None:
        catalog_row.last_console_result_at = now
        catalog_row.last_console_result_outcome = next_state
        catalog_row.updated_at = now
    run = orm.get(LiveSessionRun, turn.run_id)
    if run is not None:
        # The turn result is the Console run's terminal evidence. Keep the end
        # time and exit status the runtime reducer already wrote for the same
        # signal: its `exit_0` or explicit exit_status is richer than the turn
        # outcome.
        if run.ended_at is None:
            run.ended_at = now
            run.exit_status = error_code or next_state
        elif not run.exit_status:
            run.exit_status = error_code or next_state
        for connection_row in (
            orm.query(LiveSessionConnection)
            .filter(LiveSessionConnection.run_id == turn.run_id, LiveSessionConnection.released_at.is_(None))
            .all()
        ):
            connection_row.state = "ended"
            connection_row.released_at = now
            connection_row.last_health_at = now
            connection_row.can_send_input = False
            connection_row.can_interrupt = False
            connection_row.can_terminate = False
            connection_row.can_tail_output = False
            connection_row.can_resume = False
    next_turn = (
        orm.query(LiveConsoleTurn)
        .filter(LiveConsoleTurn.thread_id == turn.thread_id, LiveConsoleTurn.state == "queued")
        .order_by(LiveConsoleTurn.created_at.asc(), LiveConsoleTurn.id.asc())
        .first()
    )
    if next_turn is None:
        return None
    next_receipt = orm.get(LiveSessionInputReceipt, next_turn.receipt_id)
    resume_alias = (
        orm.query(LiveSessionThreadAlias)
        .filter(
            LiveSessionThreadAlias.thread_id == next_turn.thread_id,
            LiveSessionThreadAlias.provider == next_turn.provider,
            LiveSessionThreadAlias.alias_kind == "provider_session_id",
        )
        .order_by(
            LiveSessionThreadAlias.last_seen_at.desc(),
            LiveSessionThreadAlias.first_seen_at.desc(),
            LiveSessionThreadAlias.id.desc(),
        )
        .first()
    )
    next_run_id = str(uuid4())
    next_turn.run_id = next_run_id
    next_turn.state = "starting"
    next_turn.resume_provider_thread_id = resume_alias.alias_value if resume_alias is not None else None
    if resume_alias is not None:
        # Once the child thread owns its own provider_session_id, never re-fork
        # or re-inject the initial continuation brief/relocation prefix.
        next_turn.fork_from_provider_thread_id = None
        next_turn.fork_from_session_id = None
        next_turn.provider_prompt_prefix = None
    elif (
        next_turn.fork_from_session_id is None
        and next_turn.fork_from_provider_thread_id is None
        and next_turn.provider_prompt_prefix is None
    ):
        thread = orm.get(LiveSessionThread, next_turn.thread_id)
        if thread is not None and str(getattr(thread, "branch_kind", "") or "") == "continuation":
            earlier_turns = (
                orm.query(LiveConsoleTurn)
                .filter(
                    LiveConsoleTurn.thread_id == next_turn.thread_id,
                    LiveConsoleTurn.id != next_turn.id,
                )
                .order_by(LiveConsoleTurn.created_at.desc(), LiveConsoleTurn.id.desc())
                .all()
            )
            if earlier_turns and all(str(getattr(t, "state", "") or "") in {"failed", "cancelled"} for t in earlier_turns):
                failed_turn = earlier_turns[0]
                next_turn.fork_from_provider_thread_id = failed_turn.fork_from_provider_thread_id
                next_turn.fork_from_session_id = failed_turn.fork_from_session_id
                next_turn.provider_prompt_prefix = failed_turn.provider_prompt_prefix
    next_turn.updated_at = now
    if next_receipt is not None:
        next_receipt.status = "delivering"
        next_receipt.delivery_request_id = next_run_id
        next_receipt.updated_at = now
    orm.add(
        LiveSessionRun(
            id=next_run_id,
            thread_id=next_turn.thread_id,
            provider=next_turn.provider,
            host_id=next_turn.device_id,
            cwd=next_turn.cwd,
            launch_origin="console_turn",
            started_at=now,
        )
    )
    return _console_turn_dispatch_dto(orm, next_turn)


def _settle_console_turns_from_runtime(orm: Session, events: list[Any], *, observed_at: datetime) -> list[dict[str, Any]]:
    """Settle each Console turn whose adapter reported a run terminal in this batch.

    Runs inside the runtime batch's transaction, so the turn result, the run end
    and the served facts commit together or not at all. Returns the next turns
    to dispatch: freshly claimed ones, plus -- on an exact replay of a terminal
    already applied -- the durable `starting` owner a crashed dispatch left.
    """

    dispatch: list[dict[str, Any]] = []
    for event in events:
        if event.kind == "wake_signal":
            wake_turn = _enqueue_console_wake_turn(orm, event, observed_at=observed_at)
            if wake_turn is not None:
                dispatch.append(wake_turn)
            continue
        if event.kind == "invocation_closed":
            _record_console_invocation_closed_notice(orm, event, observed_at=observed_at)
            continue
        outcome = CONSOLE_TURN_OUTCOME_BY_RUN_TERMINAL.get(str((event.payload or {}).get("terminal_state") or ""))
        if (
            event.kind != "terminal_signal"
            or outcome is None
            or event.run_id is None
            or event.session_id is None
            or event.thread_id is None
            or event.device_id is None
        ):
            continue
        turn = (
            orm.query(LiveConsoleTurn)
            .filter(
                LiveConsoleTurn.run_id == str(event.run_id),
                LiveConsoleTurn.session_id == str(event.session_id),
                LiveConsoleTurn.thread_id == str(event.thread_id),
                LiveConsoleTurn.provider == event.provider,
                LiveConsoleTurn.device_id == event.device_id,
            )
            .one_or_none()
        )
        if turn is None:
            continue
        receipt = orm.get(LiveSessionInputReceipt, turn.receipt_id)
        owner_id = receipt.owner_id if receipt is not None else None
        if turn.state in CONSOLE_TURN_TERMINAL_STATES:
            next_turn = _starting_console_turn_dto(orm, thread_id=turn.thread_id) if turn.state == outcome else None
        else:
            error_code, error = _console_terminal_error(event.payload, event.provider)
            next_turn = _settle_console_turn(
                orm,
                turn,
                receipt,
                next_state=outcome,
                error=error,
                error_code=error_code,
                now=_as_aware_utc(event.occurred_at) or observed_at,
            )
        if next_turn is not None and owner_id is not None:
            dispatch.append({"owner_id": int(owner_id), "turn": next_turn})
    return dispatch


def _console_terminal_error(payload: dict[str, Any], provider: str | None) -> tuple[str | None, str | None]:
    from zerg.services.console_turn_failures import console_terminal_failure

    return console_terminal_failure(
        payload.get("terminal_state"),
        payload.get("terminal_reason"),
        payload.get("stderr_tail"),
        provider,
    )


def _canonical_outbox_value(value: Any) -> Any:
    if isinstance(value, datetime):
        return {"__longhouse_datetime__": (_as_aware_utc(value) or value).isoformat()}
    if isinstance(value, UUID):
        return str(value)
    if isinstance(value, dict):
        return {str(key): _canonical_outbox_value(item) for key, item in value.items()}
    if isinstance(value, list):
        return [_canonical_outbox_value(item) for item in value]
    return value


def _interaction_id(request_key: str) -> str:
    return str(uuid5(NAMESPACE_URL, f"longhouse-pause:{request_key}"))


def _interaction_dto(row: LiveInteractionRequest) -> dict[str, Any]:
    return {
        "id": str(row.id),
        "session_id": str(row.session_id),
        "runtime_key": str(row.runtime_key),
        "run_id": row.run_id,
        "provider": str(row.provider),
        "request_key": str(row.request_key),
        "provider_request_id": row.provider_request_id,
        "source": row.source,
        "reply_transport": row.reply_transport,
        "kind": str(row.kind),
        "status": str(row.status),
        "can_respond": bool(row.can_respond),
        "projection": _bounded_pause_projection(row.projection_json, compact=False),
        "response_payload": row.response_payload_json if isinstance(row.response_payload_json, dict) else None,
        "response_text": row.response_text,
        "occurred_at": _encode_datetime(row.occurred_at),
        "last_seen_at": _encode_datetime(row.last_seen_at),
        "resolved_at": _encode_datetime(row.resolved_at),
        "expires_at": _encode_datetime(row.expires_at),
    }


def _runtime_interaction_dto(runtime: LiveRuntimeState) -> dict[str, Any] | None:
    projection = _bounded_pause_projection(runtime.pending_interaction_projection_json, compact=False)
    request_key = str(runtime.pending_interaction_id or "").strip()
    if projection is None or not request_key:
        return None
    interaction_id = str(projection.get("id") or _interaction_id(request_key))
    provider = str(runtime.provider)
    kind = str(runtime.pending_interaction_kind or projection.get("kind") or "structured_question")
    request_prefix = f"{provider}:{runtime.runtime_key}:"
    provider_request_id = request_key[len(request_prefix) :] if request_key.startswith(request_prefix) else None
    source = None
    reply_transport = None
    if kind == "permission_prompt" and provider == "claude":
        source = "claude_permission_gate"
        reply_transport = "claude_pretooluse_pull"
    elif kind == "permission_prompt" and provider == "cursor":
        source = "cursor_permission_gate"
        reply_transport = "cursor_permission_poll"
    elif kind == "permission_prompt" and provider == "opencode":
        source = "opencode_bridge"
        reply_transport = "managed_push"
    return {
        "id": interaction_id,
        "session_id": str(runtime.session_id),
        "runtime_key": str(runtime.runtime_key),
        "provider": provider,
        "request_key": request_key,
        "provider_request_id": provider_request_id,
        "source": source,
        "reply_transport": reply_transport,
        "kind": kind,
        "status": "pending",
        "can_respond": bool(runtime.pending_interaction_can_respond),
        "projection": projection,
        "response_payload": None,
        "response_text": None,
        "occurred_at": _encode_datetime(runtime.pending_interaction_opened_at),
        "last_seen_at": _encode_datetime(runtime.pending_interaction_updated_at or runtime.updated_at),
        "resolved_at": None,
        "expires_at": projection.get("expires_at"),
    }


def _live_control_session_dto(session: Any) -> dict[str, Any]:
    return {
        "id": str(session.id),
        "provider": session.provider,
        "device_id": session.device_id,
        "device_name": session.device_name,
        "cwd": session.cwd,
        "project": session.project,
        "git_repo": session.git_repo,
        "git_branch": session.git_branch,
        "ended_at": _encode_datetime(session.ended_at),
        "closed_at": _encode_datetime(session.closed_at),
        "close_reason": session.close_reason,
        "permission_mode": session.permission_mode,
        "primary_thread_id": str(session.primary_thread_id) if session.primary_thread_id else None,
    }


class _RowReceipt:
    """Attribute access over a row mapping, so one DTO serves ORM rows and core rows."""

    def __init__(self, row: Any) -> None:
        self._row = row

    def __getattr__(self, name: str) -> Any:
        try:
            return self._row[name]
        except KeyError:
            return None


def _console_turn_state_is_fresh(
    turn: Any,
    *,
    observed_at: datetime | None = None,
    reporting_turn_ids: Collection[str] = (),
) -> bool:
    """Keep terminal evidence authoritative; age out nonterminal observations.

    A turn's `updated_at` is when it entered its state, not when anything last
    vouched for it, so a nonterminal turn older than the horizon is still
    current while its run is reporting (`reporting_turn_ids`, from
    `_console_turns_with_reporting_run`).
    """
    if getattr(turn, "terminal_at", None) is not None:
        return True
    updated_at = _as_aware_utc(getattr(turn, "updated_at", None))
    if updated_at is not None and updated_at > (observed_at or datetime.now(UTC)) - _CONSOLE_TURN_FRESHNESS:
        return True
    return str(getattr(turn, "id", "")) in reporting_turn_ids


def _console_turns_with_reporting_run(orm: Session, turns: Iterable[Any], *, observed_at: datetime) -> frozenset[str]:
    """Ids of past-horizon nonterminal `turns` whose run is still reporting.

    A turn stays `active` through a long tool call, and the turns queued behind
    it stay `queued`, while the Machine Agent restates the run's status every
    few seconds (status assertions). Without this, a long Bash call read as
    "Console activity is stale" once the turn was fifteen minutes old. A
    dispatched turn counts only its own run; a queued turn (no run yet) counts
    the run its thread is executing. The run is reporting under the rule that
    keeps it the thread's execution owner (`_open_run_holds_live_ownership`).
    """
    horizon = observed_at - _CONSOLE_TURN_FRESHNESS
    stale = [
        turn
        for turn in turns
        if getattr(turn, "terminal_at", None) is None
        and str(getattr(turn, "state", "")) in ("queued", "starting", "active", "draining")
        and not ((updated_at := _as_aware_utc(getattr(turn, "updated_at", None))) is not None and updated_at > horizon)
    ]
    if not stale:
        return frozenset()
    own_run_ids = {str(turn.run_id) for turn in stale if turn.run_id is not None}
    waiting_thread_ids = {str(turn.thread_id) for turn in stale if turn.run_id is None}
    candidates = []
    if own_run_ids:
        candidates.extend(
            orm.query(LiveSessionRun).filter(LiveSessionRun.id.in_(sorted(own_run_ids)), LiveSessionRun.ended_at.is_(None)).all()
        )
    if waiting_thread_ids:
        candidates.extend(
            orm.query(LiveSessionRun)
            .join(LiveConsoleTurn, LiveConsoleTurn.run_id == LiveSessionRun.id)
            .filter(
                LiveConsoleTurn.thread_id.in_(sorted(waiting_thread_ids)),
                LiveConsoleTurn.state.in_(("starting", "active", "draining")),
                LiveConsoleTurn.terminal_at.is_(None),
                LiveSessionRun.ended_at.is_(None),
            )
            .all()
        )
    reporting = {
        str(run.id): str(run.thread_id) for run in candidates if _open_run_holds_live_ownership(orm, run=run, observed_at=observed_at)
    }
    reporting_threads = set(reporting.values())
    return frozenset(
        str(turn.id)
        for turn in stale
        if (str(turn.run_id) in reporting if turn.run_id is not None else str(turn.thread_id) in reporting_threads)
    )


def _input_receipt_dto(
    receipt: Any,
    *,
    turn: Any | None = None,
    attachments: list[dict[str, Any]] | None = None,
    reporting_turn_ids: Collection[str] = (),
) -> dict[str, Any]:
    turn_identity = None
    # Every receipt records its origin (backfilled by _reconcile_receipt_origins).
    origin = str(getattr(receipt, "origin", None) or "user")
    if turn is not None:
        turn_identity = {
            "turn_id": str(turn.id),
            "run_id": str(turn.run_id) if turn.run_id is not None else None,
            "state": str(turn.state),
            "origin": origin,
            "is_fresh": _console_turn_state_is_fresh(turn, reporting_turn_ids=reporting_turn_ids),
        }
    return {
        "id": receipt.id,
        "owner_id": receipt.owner_id,
        "session_id": receipt.session_id,
        "provider": receipt.provider,
        "text": receipt.text,
        "intent": receipt.intent,
        "status": receipt.status,
        "client_request_id": receipt.client_request_id,
        "origin": origin,
        "payload_digest": getattr(receipt, "payload_digest", None),
        "archive_session_input_id": receipt.archive_session_input_id,
        "durable_event_id": getattr(receipt, "durable_event_id", None),
        "durable_event_at": _encode_datetime(getattr(receipt, "durable_event_at", None)),
        "delivery_request_id": receipt.delivery_request_id,
        "error_json": receipt.error_json,
        "turn": turn_identity,
        "attachments": attachments or [],
        "created_at": _encode_datetime(receipt.created_at),
        "updated_at": _encode_datetime(receipt.updated_at),
    }


def _input_attachment_dto(row: Any) -> dict[str, Any]:
    return {
        "id": str(row.id),
        "input_receipt_id": str(row.input_receipt_id),
        "owner_id": int(row.owner_id),
        "session_id": str(row.session_id),
        "mime_type": str(row.mime_type),
        "byte_size": int(row.byte_size),
        "sha256": str(row.sha256),
        "blob_path": str(row.blob_path),
        "original_filename": row.original_filename,
        "original_byte_size": int(row.original_byte_size) if row.original_byte_size is not None else None,
        "created_at": _encode_datetime(row.created_at),
        "expires_at": _encode_datetime(row.expires_at),
    }


def _input_attachment_summary_dto(row: LiveSessionInputAttachment) -> dict[str, Any]:
    """Return only bounded display metadata, never blob paths or digests."""
    return {
        "filename": str(row.original_filename or "image"),
        "mime_type": str(row.mime_type),
        "byte_size": int(row.byte_size),
    }


def _input_attachment_summaries_by_receipt(
    orm: Session,
    *,
    session_id: str,
    receipts: list[Any],
) -> dict[str, list[dict[str, Any]]]:
    owner_by_receipt_id = {str(receipt.id): int(receipt.owner_id) for receipt in receipts}
    if not owner_by_receipt_id:
        return {}

    rows = (
        orm.query(LiveSessionInputAttachment)
        .filter(
            LiveSessionInputAttachment.session_id == session_id,
            LiveSessionInputAttachment.input_receipt_id.in_(tuple(owner_by_receipt_id)),
            LiveSessionInputAttachment.owner_id.in_(tuple(sorted(set(owner_by_receipt_id.values())))),
        )
        .order_by(
            LiveSessionInputAttachment.created_at.asc(),
            LiveSessionInputAttachment.id.asc(),
        )
        .all()
    )
    summaries: dict[str, list[dict[str, Any]]] = {}
    for row in rows:
        receipt_id = str(row.input_receipt_id)
        if owner_by_receipt_id.get(receipt_id) != int(row.owner_id):
            continue
        summaries.setdefault(receipt_id, []).append(_input_attachment_summary_dto(row))
    return summaries


def _directed_input_dto(row: Any, receipt: Any | None = None) -> dict[str, Any]:
    return {
        "id": int(row.id),
        "source_session_id": str(row.source_session_id),
        "target_session_id": str(row.target_session_id),
        "text": str(row.body),
        "reply_to_id": int(row.reply_to_id) if row.reply_to_id is not None else None,
        "client_request_id": str(row.client_request_id),
        "created_at": _encode_datetime(row.created_at),
        "input_receipt": _input_receipt_dto(receipt) if receipt is not None else None,
    }


SEMANTIC_PROJECTOR_ID = "semantic-v2"
KNOWN_PROJECTORS = (SEMANTIC_PROJECTOR_ID, "search-v2", EMBEDDING_PROJECTOR_ID)


def storage_projectors_for_provider(provider: str | None) -> tuple[str, ...]:
    """Return only the derived ledgers that can do work for one provider.

    Semantic-v2 exists solely to replay Claude's sequence-dependent native
    controls.  Registering it for every provider turned a few dozen real
    Claude repairs into a 27k-row no-op backlog after restart, delaying the
    human title debt the projector was introduced to repair.
    """

    downstream = ("search-v2", EMBEDDING_PROJECTOR_ID)
    return (SEMANTIC_PROJECTOR_ID, *downstream) if str(provider or "").strip().lower() == "claude" else downstream


# Projector rows are only ever created for these names. Anything else in
# projector_state is a retired generation: EMBEDDING_PROJECTOR_ID carries the
# embedding revision and a partition suffix, so bumping either renames the
# projector and strands every row under the old name where no worker will ever
# poll them again. Those rows are derived and disposable; reap them.
ACTIVE_PROJECTORS = ("render-v2", SEMANTIC_PROJECTOR_ID, "search-v2", EMBEDDING_PROJECTOR_ID)

# Backoff applied to a "permanent" projection failure, replacing the old
# terminal quarantine. Long enough that a truly unprojectable row is cheap,
# short enough that a fix deployed today heals it today.
PERMANENT_FAILURE_RETRY_INTERVAL = timedelta(hours=1)

# A search-v2 pass rebuilds the whole session's membership and recent-text rows,
# so its disk cost scales with session length, not with what changed. Measured on
# david010 (2026-12-05): a 1,366-object session was republished every ~13 s at
# ~5.5 MB of WAL per pass, and search writes were 84% of the tenant's ~6 MiB/s,
# amplified ~12x again by btrfs metadata. After a completed pass, a session waits
# this long before it can be claimed again; revisions that arrive meanwhile
# coalesce into the next pass (desired_revision only advances). The first pass of
# a session is never delayed, deletes and replacements reset retry_at, and no
# spec promises sub-minute search freshness. 60 s cuts a hot session's passes ~4.6x.
SEARCH_REPROJECT_SETTLE = timedelta(seconds=60)


def _provider_fact_dto(row: Any) -> dict[str, Any]:
    return {
        "kind": row["kind"],
        "at": (_encode_datetime(row["at"]) if isinstance(row["at"], datetime) else str(row["at"])),
        "source_epoch": row["source_epoch"],
        "source_position": int(row["source_position"]),
        "payload": row["payload_json"],
        "commit_seq": str(row["commit_seq"]),
    }


_DELEGATION_FACT_KINDS = ("delegation.metadata", "delegation.spawn", "delegation.activity")
_SESSION_READ_DELEGATION_FACT_LIMIT = 256
_SESSION_READ_CHECKLIST_FACT_LIMIT = 256
# One row each: the newest recap, goal, provider title, usage, cost, permission
# mode, worktree and waiting summary are what the session chrome shows, and a
# long session's turn facts must never evict them.
_SESSION_READ_LATEST_FACT_KINDS = (
    "session.recap",
    "session.goal",
    "session.title",
    "step.usage",
    "session.cost",
    "session.permission_mode",
    "session.worktree",
    "delegation.waiting",
)
# Per-position turn facts, newest first, so any loaded page can anchor its footers.
_SESSION_READ_TURN_FACT_KINDS = (
    "turn.duration",
    "turn.end",
    "step.thinking",
    "message.phase",
    "tool.intent",
    "step.api_error",
    "context.compaction",
    "delegation.task_notification",
    # A background task's start (Antigravity `task-N` handles). It shares the
    # notices' newest-first window, so a start in the read always has its end
    # beside it when that end exists.
    "delegation.background",
)
_SESSION_READ_TURN_FACT_LIMIT = 2_000
_SESSION_READ_SCHEDULED_FACT_LIMIT = 256
# storage.session.read.v2 `scope`: what the caller reads after the session row.
STORAGE_SESSION_READ_SCOPES = frozenset({"page", "header", "session"})
# What a catalog detail read carries per session: the newest row of each chrome
# kind and of the two turn-ending kinds, plus bounded schedules and checklists.
_LATEST_PROVIDER_FACT_LIMITS = (
    *((kind, 1) for kind in _SESSION_READ_LATEST_FACT_KINDS),
    ("turn.duration", 1),
    ("turn.end", 1),
    # The newest failed step, read against the newest step.usage and turn.end:
    # the session state's provider failure (session_state_facts_projector).
    ("step.api_error", 1),
    ("delegation.scheduled", 32),
    ("session.checklist", 64),
    # Background task starts and ends, so the session state can list the
    # tasks still running when no live registry reports them (Antigravity).
    ("delegation.background", TASK_START_READ_LIMIT),
    ("delegation.task_notification", TASK_NOTICE_READ_LIMIT),
)
# Compact timeline rows still need transcript-backed background task and waiting
# facts for open sessions so the timeline row agrees with the detail view.
_COMPACT_DELEGATION_PROVIDER_FACT_LIMITS = (
    ("delegation.waiting", 1),
    ("turn.duration", 1),
    ("turn.end", 1),
    ("step.usage", 1),
    ("step.api_error", 1),
    ("delegation.background", TASK_START_READ_LIMIT),
    ("delegation.task_notification", TASK_NOTICE_READ_LIMIT),
)
# The busiest real session carries a few hundred screenshots; past that the
# session read stops being a bounded payload. The workspace joins what is here
# and simply has no ref for anything beyond it.
_SESSION_READ_MEDIA_REF_LIMIT = 500


def _provider_fact_rows(connection: Connection, *, session_id: str, limit: int = 200) -> list[dict[str, Any]]:
    """Newest provider facts for a session, as the list RPC serves them."""
    table = SessionProviderFact.__table__
    rows = (
        connection.execute(
            select(table)
            # Capture witnesses are rebuild inputs stored beside the raw, one per
            # envelope; they are not provider facts anyone reads.
            .where(table.c.session_id == session_id, table.c.kind.not_like("capture.%"))
            .order_by(table.c.at.desc(), table.c.source_position.desc(), table.c.id.desc())
            .limit(limit)
        )
        .mappings()
        .all()
    )
    return [_provider_fact_dto(row) for row in rows]


def _delegation_fact_rows(
    connection: Connection, *, session_id: str, limit: int = _SESSION_READ_DELEGATION_FACT_LIMIT
) -> list[dict[str, Any]]:
    """Bounded, source-ordered raw delegation observations for one session."""
    table = SessionProviderFact.__table__
    rows = (
        connection.execute(
            select(table)
            .where(table.c.session_id == session_id, table.c.kind.in_(_DELEGATION_FACT_KINDS))
            .order_by(table.c.source_position.asc(), table.c.kind.asc(), table.c.id.asc())
            .limit(limit)
        )
        .mappings()
        .all()
    )
    return [_provider_fact_dto(row) for row in rows]


def _session_read_provider_facts(connection: Connection, *, session_id: str, page_facts: bool = True) -> list[dict[str, Any]]:
    """The facts the workspace needs, from the coalesced session read.

    ``page_facts=False`` is a header read (no transcript page): it skips the
    per-position turn facts, the bulk of the payload (2,000 rows and 1.2 MB of
    JSON for a long dogfood session), and keeps only the newest turn end and
    duration that ``last_turn`` reads.
    """
    table = SessionProviderFact.__table__
    newest_first = (table.c.at.desc(), table.c.source_position.desc(), table.c.id.desc())
    rows: list[Any] = []
    latest_kinds = _SESSION_READ_LATEST_FACT_KINDS if page_facts else (*_SESSION_READ_LATEST_FACT_KINDS, "turn.duration", "turn.end")
    for kind in latest_kinds:
        rows.extend(
            connection.execute(select(table).where(table.c.session_id == session_id, table.c.kind == kind).order_by(*newest_first).limit(1))
            .mappings()
            .all()
        )
    # Schedules feed the header's crons, so both reads carry the same ones.
    rows.extend(
        connection.execute(
            select(table)
            .where(table.c.session_id == session_id, table.c.kind == "delegation.scheduled")
            .order_by(*newest_first)
            .limit(_SESSION_READ_SCHEDULED_FACT_LIMIT)
        )
        .mappings()
        .all()
    )
    if page_facts:
        rows.extend(
            connection.execute(
                select(table)
                .where(table.c.session_id == session_id, table.c.kind.in_(_SESSION_READ_TURN_FACT_KINDS))
                .order_by(*newest_first)
                .limit(_SESSION_READ_TURN_FACT_LIMIT)
            )
            .mappings()
            .all()
        )
    rows.extend(
        connection.execute(
            select(table)
            .where(table.c.session_id == session_id, table.c.kind.in_(_DELEGATION_FACT_KINDS))
            .order_by(table.c.source_position.asc(), table.c.kind.asc(), table.c.id.asc())
            .limit(_SESSION_READ_DELEGATION_FACT_LIMIT)
        )
        .mappings()
        .all()
    )
    rows.extend(
        connection.execute(
            select(table)
            .where(table.c.session_id == session_id, table.c.kind == "session.checklist")
            .order_by(*newest_first)
            .limit(_SESSION_READ_CHECKLIST_FACT_LIMIT)
        )
        .mappings()
        .all()
    )
    runtime_meta = connection.execute(
        select(FactHead.__table__.c.value_json)
        .where(
            FactHead.__table__.c.family == "runtime_meta",
            FactHead.__table__.c.session_id == session_id,
            FactHead.__table__.c.source == "runtime_meta",
        )
        .limit(1)
    ).scalar()
    return [*(_provider_fact_dto(row) for row in rows), *runtime_failure_facts(runtime_meta)]


_LATEST_PROVIDER_FACTS_SEEK = text(
    "SELECT "
    + ", ".join(column.name for column in SessionProviderFact.__table__.c)
    + " FROM session_provider_facts INDEXED BY ix_session_provider_facts_session_kind_at"
    " WHERE session_id = :session_id AND kind = :kind"
    " ORDER BY at DESC, source_position DESC, id DESC LIMIT :limit"
).columns(*SessionProviderFact.__table__.c)


def _latest_provider_facts_by_session(
    connection: Connection,
    *,
    session_ids: list[str],
    limits: tuple[tuple[str, int], ...] = _LATEST_PROVIDER_FACT_LIMITS,
) -> dict[str, list[dict[str, Any]]]:
    """Newest HUD provider facts per session for catalog reads."""
    if not session_ids:
        return {}
    # One newest-first seek per (session, kind) on ix_session_provider_facts_session_kind_at.
    # A row_number() window over every fact of these kinds ranked the whole
    # history to keep a handful: 21 ms of the 29 ms detail read for a dogfood
    # session with 5,227 step.usage facts, against ~1 ms for the seeks.
    # The index is named, not left to the planner: with some statistics it picks
    # ix_session_provider_facts_kind_at and walks every session's facts of the kind.
    by_session: dict[str, list[dict[str, Any]]] = {}
    for session_id in dict.fromkeys(session_ids):
        for kind, limit in limits:
            for row in connection.execute(
                _LATEST_PROVIDER_FACTS_SEEK,
                {"session_id": session_id, "kind": kind, "limit": limit},
            ).mappings():
                by_session.setdefault(session_id, []).append(_provider_fact_dto(row))
    return by_session


def _input_receipt_rows(connection: Connection, *, session_id: str, limit: int = 50) -> list[dict[str, Any]]:
    """Newest input receipts for a session regardless of status, for provenance."""
    table = LiveSessionInputReceipt.__table__
    turn_table = LiveConsoleTurn.__table__
    rows = (
        connection.execute(
            select(table, turn_table.c.state.label("turn_state"))
            .select_from(table.outerjoin(turn_table, turn_table.c.receipt_id == table.c.id))
            .where(table.c.session_id == session_id)
            .order_by(table.c.created_at.desc(), table.c.id.desc())
            .limit(limit)
        )
        .mappings()
        .all()
    )
    # Uploaded images per send, in upload order (the order the preview route
    # addresses them by), so a transcript row can show and name them.
    attachment_table = LiveSessionInputAttachment.__table__
    attachments: dict[str, list[dict[str, Any]]] = {}
    if rows:
        for receipt_id, filename, mime_type, byte_size in connection.execute(
            select(
                attachment_table.c.input_receipt_id,
                attachment_table.c.original_filename,
                attachment_table.c.mime_type,
                attachment_table.c.byte_size,
            )
            .where(
                attachment_table.c.session_id == session_id,
                attachment_table.c.input_receipt_id.in_([row["id"] for row in rows]),
                attachment_table.c.expires_at > datetime.now(UTC),
            )
            .order_by(attachment_table.c.created_at.asc(), attachment_table.c.id.asc())
        ):
            attachments.setdefault(str(receipt_id), []).append(
                {"filename": str(filename or "image"), "mime_type": str(mime_type), "byte_size": int(byte_size)}
            )
    # The turn's state tells a client whether a delivered send that never became
    # a transcript row was lost (its run failed before the provider read it).
    return [
        {
            **_input_receipt_dto(_RowReceipt(row)),
            "turn_state": row["turn_state"],
            "attachments": attachments.get(str(row["id"]), []),
        }
        for row in rows
    ]


def _session_read_media_refs(connection: Connection, *, session_id: str) -> list[dict[str, Any]]:
    """Active media references for one session, from the coalesced session read.

    A reference carries the provider source position of the line that mentioned
    the media, and the engine stamps a render record with that same position, so
    the workspace can place each image on the event that owns it. Bytes are never
    in this payload; the client fetches the media blob route.
    """
    refs = SessionMediaRef.__table__
    media = MediaObject.__table__
    # The preview rides the manifest as a hash, and only a preview the store
    # still holds may be offered: an object can be retired independently of the
    # image that points at it. Joining it here keeps that decision with the data
    # rather than trusting whoever wrote the link.
    thumb = media.alias("thumb")
    rows = (
        connection.execute(
            select(
                refs.c.media_hash,
                refs.c.envelope_id,
                refs.c.ref_key,
                media.c.state.label("media_state"),
                media.c.mime_type,
                media.c.byte_size,
                media.c.thumb_hash,
                media.c.width,
                media.c.height,
                thumb.c.state.label("thumb_state"),
                thumb.c.derived_from.label("thumb_derived_from"),
            )
            .select_from(
                refs.outerjoin(media, media.c.media_hash == refs.c.media_hash).outerjoin(thumb, thumb.c.media_hash == media.c.thumb_hash)
            )
            .where(refs.c.session_id == session_id, refs.c.state == "active")
            .order_by(refs.c.id.asc())
            .limit(_SESSION_READ_MEDIA_REF_LIMIT)
        )
        .mappings()
        .all()
    )
    return [_session_media_ref_dto(row) for row in rows]


def _session_media_ref_dto(row) -> dict[str, Any]:
    return {
        "media_hash": str(row["media_hash"]),
        "envelope_id": row["envelope_id"],
        "ref_key": str(row["ref_key"]),
        "media_state": row["media_state"],
        "mime_type": row["mime_type"],
        "byte_size": int(row["byte_size"]) if row["byte_size"] is not None else None,
        "thumb_hash": (row["thumb_hash"] if row["thumb_state"] == "present" and row["thumb_derived_from"] == row["media_hash"] else None),
        "width": row["width"],
        "height": row["height"],
    }


def _insert_provider_facts(
    connection: Connection,
    *,
    session_id: str,
    source_epoch: str,
    provider_facts: tuple[dict[str, Any], ...],
    commit_seq: int,
    now: datetime,
) -> int:
    """One immutable row per (session, epoch, position, kind); repeats are no-ops."""
    if not provider_facts:
        return 0
    table = SessionProviderFact.__table__
    statement = sqlite_insert(table).on_conflict_do_nothing(index_elements=["session_id", "source_epoch", "source_position", "kind"])
    rows = [
        {
            "session_id": session_id,
            "kind": str(fact["kind"]),
            "at": fact["at"],
            "source_epoch": source_epoch,
            "source_position": int(fact["source_position"]),
            "payload_json": json.dumps(fact["payload"], sort_keys=True, separators=(",", ":")),
            "commit_seq": commit_seq,
            "created_at": now,
        }
        for fact in provider_facts
    ]
    result = connection.execute(statement, rows)
    return int(result.rowcount or 0)


def _delegation_payload(fact: Mapping[str, Any]) -> dict[str, Any] | None:
    payload = fact.get("payload")
    if isinstance(payload, Mapping):
        return dict(payload)
    try:
        decoded = json.loads(str(payload))
    except (TypeError, ValueError, json.JSONDecodeError):
        return None
    return decoded if isinstance(decoded, dict) else None


def _delegation_metadata_facts(provider_facts: tuple[dict[str, Any], ...]) -> tuple[dict[str, Any], ...]:
    return tuple(
        payload
        for fact in provider_facts
        if fact.get("kind") == "delegation.metadata"
        and isinstance((payload := _delegation_payload(fact)), dict)
        and isinstance(payload.get("provider_session_id"), str)
    )


def _delegation_native_ids(*, provider_facts: tuple[dict[str, Any], ...], session_facts: Mapping[str, Any]) -> list[str]:
    ids: list[str] = []
    for value in (
        session_facts.get("provider_session_id"),
        *[payload.get("provider_session_id") for payload in _delegation_metadata_facts(provider_facts)],
        # OpenCode records the parent's native session id only in each child
        # metadata entry of the parent's delegation.spawn fact. Preserve that
        # source evidence as a provider alias so a child envelope that arrived
        # first can be adopted when this parent is committed later.
        *[
            child.get("metadata", {}).get("parentSessionId")
            for child in _spawn_child_payloads(provider_facts)
            if isinstance(child.get("metadata"), Mapping)
        ],
    ):
        native_id = str(value or "").strip()
        if native_id and native_id not in ids:
            ids.append(native_id)
    return ids


def _delegation_parent_id(*, provider_facts: tuple[dict[str, Any], ...], session_facts: Mapping[str, Any]) -> str | None:
    explicit = str(session_facts.get("parent_provider_session_id") or "").strip() or None
    candidates = {
        str(payload["parent_provider_session_id"]).strip()
        for payload in _delegation_metadata_facts(provider_facts)
        if payload.get("parent_provider_session_id")
    }
    if explicit is not None:
        return explicit if not candidates or candidates == {explicit} else None
    return next(iter(candidates)) if len(candidates) == 1 else None


def _provider_alias_values_for_session(connection: Connection, *, session_id: str, provider: str) -> list[str]:
    alias = LiveSessionThreadAlias.__table__
    thread = LiveSessionThread.__table__
    values = [
        str(row[0])
        for row in connection.execute(
            select(alias.c.alias_value)
            .select_from(alias.join(thread, thread.c.id == alias.c.thread_id))
            .where(
                thread.c.session_id == session_id,
                alias.c.provider == provider,
                alias.c.alias_kind == "provider_session_id",
            )
            .order_by(alias.c.id.asc())
        ).all()
    ]
    native_id = connection.execute(
        select(StorageSession.provider_session_id).where(StorageSession.session_id == session_id, StorageSession.provider == provider)
    ).scalar_one_or_none()
    if native_id and native_id not in values:
        values.append(str(native_id))
    return values


def _spawn_child_payloads(provider_facts: tuple[dict[str, Any], ...]) -> list[dict[str, Any]]:
    children: list[dict[str, Any]] = []
    for fact in provider_facts:
        if fact.get("kind") != "delegation.spawn":
            continue
        payload = _delegation_payload(fact)
        if not isinstance(payload, dict) or not isinstance(payload.get("children"), list):
            continue
        for child in payload["children"]:
            if not isinstance(child, Mapping) or not isinstance(child.get("provider_session_id"), str):
                continue
            children.append(
                {
                    "provider_session_id": str(child["provider_session_id"]),
                    "parent_tool_call_id": child.get("parent_tool_call_id"),
                    "metadata": child.get("metadata") if isinstance(child.get("metadata"), dict) else {},
                }
            )
            if len(children) >= _SESSION_READ_DELEGATION_FACT_LIMIT:
                return children
    return children


def _bind_spawn_child(
    connection: Connection,
    *,
    parent_session_id: str,
    parent_provider: str,
    parent_owner_id: str | None,
    parent_machine_id: str,
    parent_native_ids: list[str],
    child: Mapping[str, Any],
    commit_seq: int,
    commit_time: datetime,
    only_session_id: str | None = None,
) -> int:
    child_native_id = str(child.get("provider_session_id") or "").strip()
    if parent_owner_id is None or child_native_id in parent_native_ids:
        return 0
    storage = StorageSession.__table__
    child_session_ids: set[str] = set()
    if child_native_id:
        resolved_child = _resolve_session_id_by_provider_session_id(
            connection,
            provider=parent_provider,
            provider_session_id=child_native_id,
            owner_id=parent_owner_id,
            machine_id=parent_machine_id,
        )
        if resolved_child is not None:
            child_session_ids.add(resolved_child)
    # Storage-v2 child rows may have no live thread/native alias. Their raw
    # envelope still preserves the exact parent native pointer, so use that
    # indexed lineage column as the late-arrival key in this scope.
    if not child_session_ids and parent_native_ids:
        pointer_rows = connection.execute(
            select(storage.c.session_id).where(
                storage.c.provider == parent_provider,
                storage.c.owner_id == str(parent_owner_id),
                storage.c.machine_id == parent_machine_id,
                storage.c.is_subagent == 1,
                storage.c.subagent_parent_provider_session_id.in_(parent_native_ids),
                # A retired duplicate child is not a candidate either; counting
                # it left the live worker unresolved (same defect as parents).
                storage.c.raw_state != "retired",
                storage.c.render_state != "retired",
            )
        ).all()
        # A native-less row must already identify itself as a worker. A plain
        # fork's parent pointer is ancestry, not evidence it is the spawned
        # worker. Multiple workers sharing the pointer remain unresolved.
        if len(pointer_rows) == 1:
            child_session_ids.add(str(pointer_rows[0][0]))
    child_session_ids.discard(parent_session_id)
    if only_session_id is not None:
        child_session_ids &= {only_session_id}
    if not child_session_ids:
        return 0
    parent_native_id = parent_native_ids[0] if parent_native_ids else None
    parent_tool_call_id = str(child.get("parent_tool_call_id") or "").strip() or None
    bound = 0
    for child_session_id in child_session_ids:
        child_row = connection.execute(select(storage).where(storage.c.session_id == child_session_id)).mappings().first()
        if child_row is None:
            continue
        existing_parent_native = str(child_row["subagent_parent_provider_session_id"] or "").strip() or None
        existing_parent_session = str(child_row["subagent_parent_session_id"] or "").strip() or None
        if existing_parent_native not in (None, parent_native_id) or existing_parent_session not in (None, parent_session_id):
            continue
        hidden = int(evaluate_origin_visibility(SessionVisibilityFacts(is_subagent=True)).system_hidden)
        values: dict[str, Any] = {
            "subagent_parent_session_id": parent_session_id,
            "is_subagent": 1,
            "hidden_from_default_timeline": hidden,
            "updated_at": commit_time,
            "commit_seq": commit_seq,
        }
        if parent_native_id is not None:
            values["subagent_parent_provider_session_id"] = parent_native_id
        if parent_tool_call_id is not None and child_row["subagent_parent_tool_call_id"] is None:
            values["subagent_parent_tool_call_id"] = parent_tool_call_id
        bound += int(connection.execute(update(storage).where(storage.c.session_id == child_session_id).values(**values)).rowcount or 0)
        for policy_table in (LiveSessionCatalog.__table__, LiveTimelineCard.__table__):
            connection.execute(
                update(policy_table)
                .where(policy_table.c.session_id == child_session_id)
                .values(hidden_from_default_timeline=hidden, updated_at=commit_time)
            )
        thread = LiveSessionThread.__table__
        connection.execute(
            update(thread)
            .where(thread.c.session_id == child_session_id, thread.c.is_primary == 1)
            .values(hidden_from_default_timeline=hidden, updated_at=commit_time)
        )
    return bound


def _apply_delegation_lineage(
    connection: Connection,
    *,
    session_id: str,
    provider: str,
    owner_id: str | None,
    machine_id: str,
    native_ids: list[str],
    provider_facts: tuple[dict[str, Any], ...],
    session_facts: Mapping[str, Any] | None = None,
    commit_seq: int,
    commit_time: datetime,
) -> int:
    """Bind only owner/machine/provider-matching source observations.

    Spawn rows stay immutable provider facts. Resolved children receive native
    parent/tool lineage; an exact spawn also authorizes worker-only visibility.
    This never creates a child or infers a live pending claim from ancestry.
    """

    if owner_id is None:
        return 0
    bound = 0
    current_facts = session_facts or {}
    parent_native_id = _delegation_parent_id(provider_facts=provider_facts, session_facts=current_facts)
    parent_source_id = _normalized_parent_source_id(parent_native_id or "")
    if parent_native_id and parent_native_id not in native_ids:
        # Resolve native ids and OMP absolute parentSession paths through the
        # same scoped source identity used by commit_raw_object. Never replace
        # the raw pointer with an alias: later envelopes and audit evidence
        # must retain exactly what the provider supplied.
        parent_session_id = _resolve_session_id_by_provider_session_id(
            connection,
            provider=provider,
            provider_session_id=parent_native_id,
            owner_id=owner_id,
            machine_id=machine_id,
        )
        if parent_session_id is None:
            parent_session_id = _resolve_session_id_by_source_path(
                connection,
                provider=provider,
                source_path=parent_native_id,
                owner_id=owner_id,
                machine_id=machine_id,
            )
        current = (
            connection.execute(select(StorageSession.__table__).where(StorageSession.__table__.c.session_id == session_id))
            .mappings()
            .first()
        )
        current_parent_native = str((current or {}).get("subagent_parent_provider_session_id") or "").strip() or None
        current_parent_source = str((current or {}).get("subagent_parent_source_id") or "").strip() or None
        current_parent_session = str((current or {}).get("subagent_parent_session_id") or "").strip() or None
        if (
            parent_session_id is not None
            and parent_session_id != session_id
            and current_parent_native in (None, parent_native_id)
            and current_parent_source in (None, parent_source_id)
            and current_parent_session in (None, parent_session_id)
        ):
            values: dict[str, Any] = {
                "subagent_parent_provider_session_id": parent_native_id,
                "subagent_parent_session_id": parent_session_id,
                "updated_at": commit_time,
                "commit_seq": commit_seq,
            }
            if parent_source_id is not None:
                values["subagent_parent_source_id"] = parent_source_id
            bound += int(
                connection.execute(
                    update(StorageSession.__table__).where(StorageSession.__table__.c.session_id == session_id).values(**values)
                ).rowcount
                or 0
            )
    for child in _spawn_child_payloads(provider_facts):
        bound += _bind_spawn_child(
            connection,
            parent_session_id=session_id,
            parent_provider=provider,
            parent_owner_id=owner_id,
            parent_machine_id=machine_id,
            parent_native_ids=native_ids,
            child=child,
            commit_seq=commit_seq,
            commit_time=commit_time,
        )

    # A parent spawn can arrive before the child has an envelope. On the
    # child's later commit, inspect only a bounded owner-scoped slice of spawn
    # facts; no global source-head scan or graph is needed. A raw child may
    # have no native alias, but its exact parent pointer is still indexed.
    #
    # This scan can only ever bind the committing session: every other child
    # binds on its own commit or on its parent's (the loop above). Binding
    # others here made every commit re-resolve every child of the newest 256
    # spawn facts on the machine; with Claude subagents (no native child id)
    # that cost 0.3-2 s of writer time per commit on the dogfood catalog and
    # timed out interactive writes queued behind it.
    current = (
        connection.execute(
            select(
                StorageSession.__table__.c.subagent_parent_provider_session_id,
                StorageSession.__table__.c.subagent_parent_session_id,
            ).where(StorageSession.__table__.c.session_id == session_id)
        )
        .mappings()
        .first()
    )
    current_parent_pointer = str((current or {}).get("subagent_parent_provider_session_id") or "").strip()
    if not native_ids and not current_parent_pointer:
        return bound
    # A child keeps the first parent it is bound to (`_bind_spawn_child` refuses
    # a different one), so only that parent's spawn facts can still matter. An
    # unbound child with a pointer can only be claimed by the parent the
    # pointer resolves to, when it resolves.
    expected_parent = str((current or {}).get("subagent_parent_session_id") or "").strip() or None
    if expected_parent is None and current_parent_pointer:
        expected_parent = _resolve_session_id_by_provider_session_id(
            connection,
            provider=provider,
            provider_session_id=current_parent_pointer,
            owner_id=owner_id,
            machine_id=machine_id,
        )
    rows = (
        connection.execute(
            _NEWEST_SCOPED_SPAWN_FACTS,
            {
                "session_id": session_id,
                "owner_id": str(owner_id),
                "machine_id": machine_id,
                "provider": provider,
                "limit": _SESSION_READ_DELEGATION_FACT_LIMIT,
            },
        )
        .mappings()
        .all()
    )
    for row in rows:
        if expected_parent is not None and str(row["session_id"]) != expected_parent:
            continue
        try:
            payload = json.loads(str(row["payload_json"]))
        except (TypeError, ValueError, json.JSONDecodeError):
            continue
        if not isinstance(payload, dict) or not isinstance(payload.get("children"), list):
            continue
        for child in payload["children"]:
            child_native_id = str(child.get("provider_session_id") or "").strip() if isinstance(child, Mapping) else ""
            if not child_native_id and not current_parent_pointer:
                # A native-less child resolves only through its parent pointer;
                # this session has none, so it cannot be that child.
                continue
            if isinstance(child, Mapping) and (not native_ids or not child_native_id or child_native_id in native_ids):
                child_metadata = child.get("metadata") if isinstance(child.get("metadata"), Mapping) else {}
                parent_pointer = str(child_metadata.get("parentSessionId") or "").strip()
                if parent_pointer and _resolve_session_id_by_provider_session_id(
                    connection,
                    provider=provider,
                    provider_session_id=parent_pointer,
                    owner_id=owner_id,
                    machine_id=machine_id,
                ) != str(row["session_id"]):
                    # Multiple scoped spawn facts for one native parent pointer
                    # are ambiguous; leave the child unresolved rather than
                    # selecting whichever fact happens to be newest.
                    continue
                parent_native_ids = _provider_alias_values_for_session(
                    connection,
                    session_id=str(row["session_id"]),
                    provider=provider,
                )
                parent_native_ids.extend(
                    value
                    for value in _delegation_native_ids(
                        provider_facts=(
                            {
                                "kind": "delegation.spawn",
                                "payload": payload,
                            },
                        ),
                        session_facts={},
                    )
                    if value not in parent_native_ids
                )
                bound += _bind_spawn_child(
                    connection,
                    parent_session_id=str(row["session_id"]),
                    parent_provider=provider,
                    parent_owner_id=owner_id,
                    parent_machine_id=machine_id,
                    parent_native_ids=parent_native_ids,
                    child=child,
                    commit_seq=commit_seq,
                    commit_time=commit_time,
                    only_session_id=session_id,
                )
    return bound


def _open_run_holds_live_ownership(orm: Session, *, run: LiveSessionRun, observed_at: datetime) -> bool:
    """Whether an unended run still owns its provider thread right now.

    `ended_at IS NULL` alone is not ownership. A wrapper killed before it could
    ship its terminal fact (closed terminal, SIGKILL, machine sleep) leaves a
    run row that nothing ever reconciles, and the run is then indistinguishable
    from a live one to any reader that only looks at the column. The product's
    own horizon is the control lease (`_CONTROL_LEASE_TTL`, the same one
    `get_live_control_grant` fails closed on): a run whose attachment the machine
    has not stamped inside that window -- and which has published no runtime
    signal, asserted or otherwise, inside it -- is an orphan, not a second
    execution owner. Registration in flight is the remaining case that must still
    win: a pending, unexpired launch attempt is a resume that has not reported
    yet.

    The attachment's *state* does not decide this. A `detached` connection with a
    current stamp is a wrapper still reporting on this thread (the channel is
    only whether Longhouse holds the leash), while `attached` with a stale stamp
    is a process that stopped talking. Freshness is the signal; state is not.
    """

    lease_floor = observed_at - _CONTROL_LEASE_TTL
    live_control = (
        orm.query(LiveSessionConnection.id)
        .filter(
            LiveSessionConnection.run_id == str(run.id),
            LiveSessionConnection.released_at.is_(None),
            LiveSessionConnection.state.in_(("attached", "detached", "degraded")),
            LiveSessionConnection.last_health_at.is_not(None),
            LiveSessionConnection.last_health_at > lease_floor,
        )
        .first()
    )
    if live_control is not None:
        return True
    fresh_signal = (
        orm.query(LiveRuntimeState.runtime_key)
        .filter(
            LiveRuntimeState.run_id == str(run.id),
            LiveRuntimeState.terminal_state.is_(None),
            or_(
                LiveRuntimeState.freshness_expires_at > observed_at,
                LiveRuntimeState.last_runtime_signal_at > lease_floor,
                LiveRuntimeState.last_asserted_at > lease_floor,
                LiveRuntimeState.updated_at > lease_floor,
            ),
        )
        .first()
    )
    if fresh_signal is not None:
        return True
    pending_attempt = (
        orm.query(LiveSessionLaunchAttempt.id)
        .filter(
            LiveSessionLaunchAttempt.run_id == str(run.id),
            LiveSessionLaunchAttempt.state == "pending",
            or_(
                LiveSessionLaunchAttempt.expires_at.is_(None),
                LiveSessionLaunchAttempt.expires_at > observed_at,
            ),
        )
        .first()
    )
    return pending_attempt is not None


def _retire_orphaned_open_run(orm: Session, *, run: LiveSessionRun, observed_at: datetime) -> None:
    """End an unended run whose execution owner stopped reporting.

    Mirrors the terminal-evidence path (`_apply_exact_run_terminal_evidence`):
    the run ends and its control attachments close, so nothing is served as
    open and no stale `can_*` capability outlives the owner.
    """

    run.ended_at = observed_at
    run.exit_status = "stale_run_superseded"
    # Defense-in-depth: if an orphaned Console turn run is retired, settle its
    # turn row so it cannot remain non-terminal while its run is ended.
    for turn in (
        orm.query(LiveConsoleTurn)
        .filter(
            LiveConsoleTurn.run_id == str(run.id),
            LiveConsoleTurn.state.in_(("queued", "starting", "active", "draining")),
        )
        .all()
    ):
        turn.state = "failed"
        turn.terminal_at = observed_at
        turn.updated_at = observed_at
        turn.error = "superseded_by_helm_resume"
        receipt = orm.get(LiveSessionInputReceipt, turn.receipt_id)
        if receipt is not None and receipt.status in {"queued", "delivering"}:
            receipt.status = "failed"
            receipt.updated_at = observed_at
    for connection in (
        orm.query(LiveSessionConnection)
        .filter(
            LiveSessionConnection.run_id == str(run.id),
            LiveSessionConnection.released_at.is_(None),
        )
        .all()
    ):
        connection.state = "ended"
        connection.released_at = observed_at
        connection.last_health_at = observed_at
        connection.can_send_input = 0
        connection.can_interrupt = 0
        connection.can_terminate = 0
        connection.can_tail_output = 0
        connection.can_resume = 0


def _storage_catalog_compat_row(row) -> dict[str, Any]:
    ai_title = str(row["anchor_title"] or "").strip()
    return {
        "session_id": str(row["session_id"]),
        "provider": str(row["provider"]),
        "environment": str(row["environment"]),
        "project": row["project"],
        "device_id": str(row["machine_id"]),
        "device_name": str(row["machine_id"]),
        "cwd": row["cwd"],
        "git_repo": row["git_repo"],
        "git_branch": row["git_branch"],
        "started_at": row["started_at"],
        "ended_at": row["ended_at"],
        # Storage ``ended_at`` is the transcript/source high-water timestamp.
        # Session closure is explicit, monotonic catalog state and must never
        # be inferred from a quiet or fully shipped transcript.
        "closed_at": None,
        "close_reason": None,
        "last_activity_at": row["last_activity_at"],
        "user_messages": int(row["user_messages"]),
        "assistant_messages": int(row["assistant_messages"]),
        "tool_calls": int(row["tool_calls"]),
        "summary": None,
        "summary_title": row["summary_title"],
        "anchor_title": ai_title or None,
        "anchor_title_source": (row["anchor_title_source"] if ai_title else None),
        "title_retry_at": row["title_retry_at"],
        "title_last_error": row["title_last_error"],
        "first_user_message_preview": row["first_user_message_preview"],
        "transcript_revision": int(row["transcript_revision"]),
        "summary_revision": 0,
        "last_console_result_at": None,
        "last_console_result_outcome": None,
        "last_read_at": None,
        "done_at": None,
        "last_user_input_at": row["last_user_input_at"],
        "turn_state": row.get("turn_state"),
        "primary_thread_id": None,
        "notification_muted": bool(row["notification_muted"]),
        "origin_kind": row["origin_kind"],
        "hidden_from_default_timeline": int(row["hidden_from_default_timeline"]),
        "user_hidden_from_timeline": int(row["user_hidden_from_timeline"] or 0),
        "user_hidden_at": row["user_hidden_at"],
        "launch_actor": row["launch_actor"],
        "launch_surface": row["launch_surface"],
        "permission_mode": "bypass",
        # Storage rows carry no posture of their own, so this is a placeholder
        # rather than an observation. Leaving the source unset is what keeps a
        # caller from reading it as one.
        "permission_mode_source": None,
    }


def _machine_is_automation(connection: Connection, *, owner_id: object, machine_id: str) -> bool:
    """Whether the owner marked this machine's credentials automation.

    Read inside the commit's own transaction, not from the request's auth
    snapshot, so an envelope authenticated just before the machine was marked
    cannot slip past both the backfill and ingest
    (docs/specs/automation-machine-credentials.md).
    """

    if owner_id is None:
        return False
    try:
        owner = int(str(owner_id))
    except ValueError:
        return False
    token = LiveDeviceToken.__table__
    return (
        connection.execute(
            select(token.c.id)
            .where(
                token.c.owner_id == owner,
                token.c.device_id == machine_id,
                token.c.revoked_at.is_(None),
                token.c.automation.is_(True),
            )
            .limit(1)
        ).first()
        is not None
    )


_STORAGE_CATALOG_OVERLAY_FIELDS = frozenset(
    {
        "ended_at",
        "last_activity_at",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "summary_title",
        "anchor_title",
        "anchor_title_source",
        "title_retry_at",
        "title_last_error",
        "first_user_message_preview",
        "transcript_revision",
        "turn_state",
    }
)
_STORAGE_CATALOG_FALLBACK_FIELDS = frozenset(
    {
        "project",
        "cwd",
        "git_repo",
        "git_branch",
        "device_name",
        "origin_kind",
        "launch_actor",
        "launch_surface",
    }
)


def _merge_storage_catalog_row(storage_row, live_catalog_row) -> dict[str, Any]:
    """Combine archive facts with live session identity and disposition.

    Storage owns transcript/archive progress. The live catalog owns explicit
    closure, control identity, launch provenance, and user preferences. A
    storage-only historical session remains open at the session level even if
    its transcript has an ``ended_at`` high-water mark.
    """

    storage_catalog = _storage_catalog_compat_row(storage_row)
    if live_catalog_row is None:
        return storage_catalog

    merged = dict(live_catalog_row)
    for field in _STORAGE_CATALOG_OVERLAY_FIELDS:
        merged[field] = storage_catalog[field]
    for field in _STORAGE_CATALOG_FALLBACK_FIELDS:
        if merged.get(field) is None:
            merged[field] = storage_catalog[field]
    return merged


def _legacy_migration_run_dto(row) -> dict[str, Any]:
    return {
        "run_id": str(row["run_id"]),
        "legacy_high_watermark": str(row["legacy_high_watermark"]),
        "expected_session_count": int(row["expected_session_count"]),
        "state": str(row["state"]),
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "updated_at": _encode_datetime(row["updated_at"]),
        "completed_at": _encode_datetime(row["completed_at"]),
    }


def _legacy_migration_summary(connection, run_id: str) -> dict[str, Any]:
    rows = LegacyMigrationSession.__table__
    state_counts = {
        str(state): int(count)
        for state, count in connection.execute(
            select(rows.c.state, func.count()).where(rows.c.run_id == run_id).group_by(rows.c.state)
        ).all()
    }
    totals = connection.execute(
        select(
            func.count(),
            func.coalesce(func.sum(rows.c.source_expected), 0),
            func.coalesce(func.sum(rows.c.source_covered), 0),
            func.coalesce(func.sum(rows.c.source_missing), 0),
            func.coalesce(func.sum(rows.c.media_expected), 0),
            func.coalesce(func.sum(rows.c.media_covered), 0),
            func.coalesce(func.sum(rows.c.media_missing), 0),
        ).where(rows.c.run_id == run_id)
    ).one()
    return {
        "registered_session_count": int(totals[0]),
        "state_counts": {state: state_counts.get(state, 0) for state in ("pending", "migrating", "verified", "degraded")},
        "source_expected": int(totals[1]),
        "source_covered": int(totals[2]),
        "source_missing": int(totals[3]),
        "media_expected": int(totals[4]),
        "media_covered": int(totals[5]),
        "media_missing": int(totals[6]),
    }


def _storage_card_compat_row(row) -> dict[str, Any]:
    title = sanitize_timeline_title(row["anchor_title"], max_words=6) or sanitize_timeline_title(
        row["first_user_message_preview"], max_words=6
    )
    return {
        "session_id": str(row["session_id"]),
        "last_activity_at": row["last_activity_at"],
        "summary_title": title,
        "first_user_message_preview": row["first_user_message_preview"],
        "user_messages": int(row["user_messages"]),
        "assistant_messages": int(row["assistant_messages"]),
        "tool_calls": int(row["tool_calls"]),
        "transcript_revision": int(row["transcript_revision"]),
        "archive_state": "current" if row["render_state"] == "ready" else "pending",
    }


def _raw_transcript_heads(connection: Connection, session_ids: Sequence[str]) -> dict[str, Mapping[str, Any]]:
    """Each session's newest rendered raw commit and newest append, by session id.

    Equal to ``max(commit_seq)`` over live raw objects that carry a live render
    and ``max(sealed_at)`` over live raw objects, grouped by session. Grouping
    visited every raw object of the session and probed render_objects for each:
    83 ms for a 15k-object session on david010, paid by every timeline card and
    session read that included it. Each value is now one backward walk of
    ``ix_raw_objects_session_commit`` / ``ix_raw_objects_session_sealed`` that
    stops at its first match. Sessions with no live raw object are absent, as
    they were from the grouped read.
    """

    requested = list(dict.fromkeys(str(value) for value in session_ids))
    if not requested:
        return {}
    rows = connection.execute(_raw_transcript_heads_statement(), {"raw_transcript_ids_json": json.dumps(requested)}).mappings()
    return {str(row["session_id"]): row for row in rows if row["last_append_at"] is not None}


@functools.cache
def _raw_transcript_heads_statement() -> Any:
    """``_raw_transcript_heads``'s statement, built once; the ids are one bound JSON array."""

    # json_each drives one row per requested id; SQLite cannot name a VALUES
    # list's columns, and IN (...) has no row to correlate against.
    ids = (
        func.json_each(bindparam("raw_transcript_ids_json", type_=String()))
        .table_valued(column("value", String))
        .alias("raw_transcript_ids")
    )
    raw = LiveRawObject.__table__
    source_revision = (
        select(raw.c.commit_seq)
        .where(
            raw.c.session_id == ids.c.value,
            raw.c.retired_at.is_(None),
            select(RenderObject.object_id)
            .where(
                RenderObject.source_envelope_id == raw.c.envelope_id,
                RenderObject.retired_at.is_(None),
            )
            .exists(),
        )
        .order_by(raw.c.commit_seq.desc())
        .limit(1)
        .scalar_subquery()
    )
    last_append_at = (
        select(raw.c.sealed_at)
        .where(raw.c.session_id == ids.c.value, raw.c.retired_at.is_(None))
        .order_by(raw.c.sealed_at.desc())
        .limit(1)
        .scalar_subquery()
    )
    statement = select(
        ids.c.value.label("session_id"),
        source_revision.label("source_revision"),
        last_append_at.label("last_append_at"),
    ).select_from(ids)
    statement._generate_cache_key()
    return statement


@functools.cache
def _session_fact_statements() -> SimpleNamespace:
    """Every statement ``_assemble_session_facts`` runs, built once with its values bound.

    Building these selects and generating their cache keys was most of the
    assembly's cost: ~4 ms of Python per session on the dogfood catalog,
    against 0.35 ms in SQLite. Lists bind as expanding parameters, exactly as
    ``in_([...])`` binds them when built per call.
    """

    catalog_table = LiveSessionCatalog.__table__
    card_table = LiveTimelineCard.__table__
    runtime_table = LiveRuntimeState.__table__
    interaction_table = LiveInteractionRequest.__table__
    heartbeat_table = LiveHeartbeatStamp.__table__
    readiness_table = LiveLaunchReadiness.__table__
    thread_table = LiveSessionThread.__table__
    run_table = LiveSessionRun.__table__
    connection_table = LiveSessionConnection.__table__
    control_lease_table = LiveControlLease.__table__
    live_preview_table = LiveSessionLivePreview.__table__
    alias_table = LiveSessionThreadAlias.__table__
    console_turn_table = LiveConsoleTurn.__table__
    storage_table = StorageSession.__table__
    live_session_table = LiveSession.__table__
    tombstone_table = LiveSessionTombstone.__table__
    outbox_table = LiveArchiveOutbox.__table__
    receipt_table = LiveSessionInputReceipt.__table__
    session_ids = bindparam("session_ids", expanding=True)
    thread_ids = bindparam("thread_ids", expanding=True)
    observed_at = bindparam("observed_at", type_=DateTime(timezone=True))
    turn_priority = ("queued", "starting", "active", "draining")

    ranked_console_prompts = (
        select(
            console_turn_table.c.session_id,
            func.substr(receipt_table.c.text, 1, 500).label("console_prompt_preview"),
            func.row_number()
            .over(
                partition_by=console_turn_table.c.session_id,
                order_by=(console_turn_table.c.created_at.asc(), console_turn_table.c.id.asc()),
            )
            .label("prompt_rank"),
        )
        .select_from(console_turn_table.join(receipt_table, receipt_table.c.id == console_turn_table.c.receipt_id))
        .where(
            console_turn_table.c.session_id.in_(bindparam("console_session_ids", expanding=True)),
            func.coalesce(console_turn_table.c.origin, "user") == "user",
            func.length(func.trim(receipt_table.c.text)) > 0,
        )
        .subquery()
    )
    ranked_control_leases = (
        select(
            control_lease_table,
            func.row_number()
            .over(
                partition_by=control_lease_table.c.session_id,
                order_by=(control_lease_table.c.heartbeat_at.desc(), control_lease_table.c.id.desc()),
            )
            .label("lease_rank"),
        )
        .where(control_lease_table.c.session_id.in_(session_ids))
        .subquery()
    )
    statements = SimpleNamespace(
        tombstoned=select(tombstone_table.c.session_id).where(tombstone_table.c.session_id.in_(session_ids)),
        catalogs=select(catalog_table).where(catalog_table.c.session_id.in_(session_ids)),
        cards=select(card_table).where(card_table.c.session_id.in_(session_ids)),
        storage=select(storage_table).where(
            storage_table.c.session_id.in_(session_ids),
            ~select(tombstone_table.c.session_id).where(tombstone_table.c.session_id == storage_table.c.session_id).exists(),
        ),
        owners=select(live_session_table.c.session_id, live_session_table.c.owner_id).where(
            live_session_table.c.session_id.in_(session_ids)
        ),
        launch_owners=select(
            LiveSessionLaunchAttempt.__table__.c.session_id,
            LiveSessionLaunchAttempt.__table__.c.owner_id,
        ).where(
            LiveSessionLaunchAttempt.__table__.c.session_id.in_(bindparam("launch_owner_session_ids", expanding=True)),
            LiveSessionLaunchAttempt.__table__.c.owner_id.is_not(None),
        ),
        console_owners=select(
            outbox_table.c.idempotency_key,
            func.json_extract(outbox_table.c.payload_json, "$.session.owner_id").label("owner_id"),
        ).where(outbox_table.c.idempotency_key.in_(bindparam("outbox_keys", expanding=True))),
        render_revisions=select(RenderGeneration.generation_id, RenderGeneration.commit_seq).where(
            RenderGeneration.generation_id.in_(bindparam("render_generation_ids", expanding=True))
        ),
        runtime=select(runtime_table)
        .where(runtime_table.c.session_id.in_(session_ids))
        .order_by(
            runtime_table.c.updated_at.desc(),
            runtime_table.c.runtime_version.desc(),
            runtime_table.c.runtime_key.desc(),
        ),
        readiness=select(readiness_table).where(readiness_table.c.session_id.in_(session_ids)),
        pending_interactions=select(interaction_table)
        .where(
            interaction_table.c.session_id.in_(session_ids),
            interaction_table.c.status == "pending",
            or_(interaction_table.c.expires_at.is_(None), interaction_table.c.expires_at > observed_at),
        )
        .order_by(
            interaction_table.c.last_seen_at.desc(),
            interaction_table.c.occurred_at.desc(),
            interaction_table.c.id.desc(),
        ),
        latest_heartbeat=select(heartbeat_table)
        .where(heartbeat_table.c.device_id == bindparam("device_id"))
        .order_by(heartbeat_table.c.received_at.desc(), heartbeat_table.c.id.desc())
        .limit(1),
        threads=select(thread_table)
        .where(thread_table.c.session_id.in_(session_ids))
        .order_by(thread_table.c.created_at.asc(), thread_table.c.id.asc()),
        # An active open run (ended_at IS NULL) always outranks already-ended
        # runs on the same thread; otherwise a fast retry/continuation sharing
        # the same started_at tick would let random UUID4 id ordering hide the
        # active run behind the ended one.
        runs=select(run_table)
        .where(run_table.c.thread_id.in_(thread_ids))
        .order_by(
            run_table.c.ended_at.is_(None).desc(),
            run_table.c.started_at.desc(),
            run_table.c.ended_at.desc(),
            run_table.c.id.desc(),
        ),
        connections=select(connection_table)
        .where(connection_table.c.run_id.in_(bindparam("run_ids", expanding=True)))
        .order_by(connection_table.c.acquired_at.asc(), connection_table.c.id.asc()),
        console_turns=select(console_turn_table)
        .where(
            console_turn_table.c.session_id.in_(session_ids),
            console_turn_table.c.state.in_(turn_priority),
        )
        .order_by(console_turn_table.c.created_at.asc(), console_turn_table.c.id.asc()),
        console_prompts=select(ranked_console_prompts.c.session_id, ranked_console_prompts.c.console_prompt_preview).where(
            ranked_console_prompts.c.prompt_rank == 1
        ),
        control_leases=select(ranked_control_leases)
        .where(ranked_control_leases.c.lease_rank <= 8)
        .order_by(
            ranked_control_leases.c.session_id.asc(),
            ranked_control_leases.c.heartbeat_at.desc(),
            ranked_control_leases.c.id.desc(),
        ),
        live_previews=select(live_preview_table).where(
            live_preview_table.c.session_id.in_(session_ids),
            live_preview_table.c.superseded_at.is_(None),
        ),
        aliases=select(alias_table)
        .where(alias_table.c.thread_id.in_(thread_ids))
        .order_by(alias_table.c.last_seen_at.desc(), alias_table.c.id.desc()),
        ever_managed_threads=select(run_table.c.thread_id)
        .join(connection_table, connection_table.c.run_id == run_table.c.id)
        .where(run_table.c.thread_id.in_(thread_ids))
        .distinct(),
        runtime_meta=select(FactHead.__table__.c.session_id, FactHead.__table__.c.value_json).where(
            FactHead.__table__.c.family == "runtime_meta",
            FactHead.__table__.c.session_id.in_(session_ids),
        ),
    )
    for statement in vars(statements).values():
        statement._generate_cache_key()
    return statements


_MAX_CONTINUATION_CHAIN_DEPTH = 64


def _resolve_continuation_lineages(
    connection,
    *,
    session_ids: list[str],
    primary_by_session: Mapping[str, Mapping[str, Any]],
    catalogs: Mapping[str, Mapping[str, Any]],
    storage_rows: Mapping[str, Mapping[str, Any]],
) -> dict[str, dict[str, Any]]:
    """Resolve linear ``branch_kind='continuation'`` chains for a batch of sessions.

    Zero extra work on the fast path when no session in the batch is part of a
    continuation chain (no ``branch_kind='continuation'`` parent or child).
    """

    if not session_ids:
        return {}
    thread_tbl = LiveSessionThread.__table__
    tombstone_tbl = LiveSessionTombstone.__table__
    alias_tbl = LiveSessionThreadAlias.__table__
    cat_tbl = LiveSessionCatalog.__table__
    storage_tbl = StorageSession.__table__

    not_tombstoned_thread = ~select(tombstone_tbl.c.session_id).where(tombstone_tbl.c.session_id == thread_tbl.c.session_id).exists()

    # Check if any session in this batch has a non-tombstoned continuation child.
    forward_rows = (
        connection.execute(
            select(thread_tbl.c.parent_session_id, thread_tbl.c.session_id, thread_tbl.c.created_at)
            .where(
                thread_tbl.c.parent_session_id.in_(session_ids),
                thread_tbl.c.branch_kind == "continuation",
                thread_tbl.c.is_primary == 1,
                not_tombstoned_thread,
            )
            .order_by(thread_tbl.c.created_at.desc(), thread_tbl.c.session_id.desc())
        )
        .mappings()
        .all()
    )
    direct_child_by_parent: dict[str, str] = {}
    for row in forward_rows:
        parent_id = str(row["parent_session_id"] or "")
        child_id = str(row["session_id"] or "")
        if parent_id and child_id and parent_id not in direct_child_by_parent:
            direct_child_by_parent[parent_id] = child_id

    involved = [
        sid
        for sid in session_ids
        if sid in direct_child_by_parent
        or (
            primary_by_session.get(sid) is not None
            and str(primary_by_session[sid].get("branch_kind") or "") == "continuation"
            and bool(primary_by_session[sid].get("parent_session_id"))
        )
    ]
    if not involved:
        return {}

    # Cache thread rows by session_id as we walk up/down across chains.
    thread_cache: dict[str, Mapping[str, Any] | None] = {sid: primary_by_session.get(sid) for sid in session_ids}
    child_cache: dict[str, str | None] = {sid: direct_child_by_parent.get(sid) for sid in session_ids}

    def _get_primary_thread(sid: str) -> Mapping[str, Any] | None:
        if sid not in thread_cache:
            row = (
                connection.execute(
                    select(
                        thread_tbl.c.id,
                        thread_tbl.c.session_id,
                        thread_tbl.c.parent_session_id,
                        thread_tbl.c.branch_kind,
                    )
                    .where(
                        thread_tbl.c.session_id == sid,
                        thread_tbl.c.is_primary == 1,
                        not_tombstoned_thread,
                    )
                    .limit(1)
                )
                .mappings()
                .first()
            )
            thread_cache[sid] = row
        return thread_cache[sid]

    def _get_continuation_child(sid: str) -> str | None:
        if sid not in child_cache:
            row = (
                connection.execute(
                    select(thread_tbl.c.session_id)
                    .where(
                        thread_tbl.c.parent_session_id == sid,
                        thread_tbl.c.branch_kind == "continuation",
                        thread_tbl.c.is_primary == 1,
                        not_tombstoned_thread,
                    )
                    .order_by(thread_tbl.c.created_at.desc(), thread_tbl.c.session_id.desc())
                    .limit(1)
                )
                .mappings()
                .first()
            )
            child_cache[sid] = str(row["session_id"]) if row is not None and row["session_id"] else None
        return child_cache[sid]

    tombstone_cache: dict[str, bool] = {}

    def _is_tombstoned(sid: str) -> bool:
        if sid not in tombstone_cache:
            tombstone_cache[sid] = bool(
                connection.execute(select(tombstone_tbl.c.session_id).where(tombstone_tbl.c.session_id == sid).limit(1)).first()
            )
        return tombstone_cache[sid]

    paths_by_session: dict[str, tuple[list[str], list[str]]] = {}
    needed_meta_ids: set[str] = set()
    needed_child_thread_ids: dict[str, str] = {}

    for sid in involved:
        # Walk up ancestors.
        ancestors: list[str] = [sid]
        seen: set[str] = {sid}
        cur = sid
        for _ in range(_MAX_CONTINUATION_CHAIN_DEPTH):
            thread = _get_primary_thread(cur)
            if thread is None or str(thread.get("branch_kind") or "") != "continuation":
                break
            parent_sid = str(thread.get("parent_session_id") or "").strip()
            if not parent_sid or parent_sid in seen or _is_tombstoned(parent_sid):
                break
            seen.add(parent_sid)
            ancestors.append(parent_sid)
            cur = parent_sid
        ancestors.reverse()

        # Walk down descendants to the writable head.
        descendants: list[str] = []
        cur = sid
        for _ in range(_MAX_CONTINUATION_CHAIN_DEPTH):
            child_sid = _get_continuation_child(cur)
            if not child_sid or child_sid in seen:
                break
            seen.add(child_sid)
            descendants.append(child_sid)
            cur = child_sid

        path_ids = ancestors
        chain_ids = ancestors + descendants
        if len(chain_ids) <= 1:
            continue
        paths_by_session[sid] = (path_ids, chain_ids)
        needed_meta_ids.add(chain_ids[0])
        needed_meta_ids.add(chain_ids[-1])
        for child_sid in path_ids[1:]:
            t = _get_primary_thread(child_sid)
            if t is not None and t.get("id"):
                needed_child_thread_ids[str(t["id"])] = child_sid

    if not paths_by_session:
        return {}

    # Batch-fetch forked_from_provider_session_id aliases so workspace knows
    # which continuation segments are native forks vs handoff briefs.
    forked_session_ids: set[str] = set()
    if needed_child_thread_ids:
        alias_rows = (
            connection.execute(
                select(alias_tbl.c.thread_id).where(
                    alias_tbl.c.thread_id.in_(list(needed_child_thread_ids)),
                    alias_tbl.c.alias_kind == "forked_from_provider_session_id",
                )
            )
            .scalars()
            .all()
        )
        for tid in alias_rows:
            mapped_sid = needed_child_thread_ids.get(str(tid))
            if mapped_sid:
                forked_session_ids.add(mapped_sid)

    # Batch-fetch root & head catalog/storage metadata not already loaded.
    missing_meta_ids = [mid for mid in needed_meta_ids if mid not in catalogs or mid not in storage_rows]
    extra_catalogs: dict[str, Mapping[str, Any]] = {}
    extra_storage: dict[str, Mapping[str, Any]] = {}
    if missing_meta_ids:
        extra_catalogs = {
            str(r["session_id"]): r
            for r in connection.execute(
                select(
                    cat_tbl.c.session_id,
                    cat_tbl.c.anchor_title,
                    cat_tbl.c.anchor_title_source,
                    cat_tbl.c.summary_title,
                    cat_tbl.c.first_user_message_preview,
                    cat_tbl.c.device_id,
                    cat_tbl.c.device_name,
                    cat_tbl.c.environment,
                ).where(cat_tbl.c.session_id.in_(missing_meta_ids))
            ).mappings()
        }
        extra_storage = {
            str(r["session_id"]): r
            for r in connection.execute(
                select(
                    storage_tbl.c.session_id,
                    storage_tbl.c.anchor_title,
                    storage_tbl.c.anchor_title_source,
                    storage_tbl.c.summary_title,
                    storage_tbl.c.first_user_message_preview,
                    storage_tbl.c.machine_id,
                    storage_tbl.c.environment,
                ).where(storage_tbl.c.session_id.in_(missing_meta_ids))
            ).mappings()
        }

    def _meta_for(mid: str) -> tuple[Mapping[str, Any], Mapping[str, Any]]:
        return (catalogs.get(mid) or extra_catalogs.get(mid) or {}, storage_rows.get(mid) or extra_storage.get(mid) or {})

    lineages: dict[str, dict[str, Any]] = {}
    for sid, (path_ids, chain_ids) in paths_by_session.items():
        root_id = chain_ids[0]
        head_id = chain_ids[-1]
        root_cat, root_st = _meta_for(root_id)
        head_cat, head_st = _meta_for(head_id)
        root_anchor = root_cat.get("anchor_title") or root_st.get("anchor_title")
        root_anchor_source = root_cat.get("anchor_title_source") or root_st.get("anchor_title_source")
        root_summary = root_cat.get("summary_title") or root_st.get("summary_title")
        root_first = root_cat.get("first_user_message_preview") or root_st.get("first_user_message_preview")
        root_origin_label = (
            root_cat.get("device_name")
            or root_cat.get("device_id")
            or root_st.get("machine_id")
            or root_cat.get("environment")
            or root_st.get("environment")
        )
        head_origin_label = (
            head_cat.get("device_name")
            or head_cat.get("device_id")
            or head_st.get("machine_id")
            or head_cat.get("environment")
            or head_st.get("environment")
        )
        lineages[sid] = {
            "root_session_id": root_id,
            "head_session_id": head_id,
            "path_session_ids": path_ids,
            "chain_session_ids": chain_ids,
            "continuation_count": len(chain_ids),
            "forked_session_ids": [pid for pid in path_ids[1:] if pid in forked_session_ids],
            "root_anchor_title": _truncate_utf8(str(root_anchor), 255) if root_anchor else None,
            "root_anchor_title_source": str(root_anchor_source) if root_anchor_source else None,
            "root_summary_title": _truncate_utf8(str(root_summary), 255) if root_summary else None,
            "root_first_user_message_preview": _truncate_utf8(str(root_first), 384) if root_first else None,
            "root_origin_label": str(root_origin_label) if root_origin_label else None,
            "head_origin_label": str(head_origin_label) if head_origin_label else None,
        }
    return lineages


def _assemble_session_facts(
    connection,
    *,
    session_ids: list[str],
    observed_at: datetime,
    compact: bool,
) -> list[dict[str, Any]]:
    """Bulk-load response-relevant session facts without presentation inference."""

    if not session_ids:
        return []
    statements = _session_fact_statements()
    tombstoned_session_ids = {
        str(row["session_id"]) for row in connection.execute(statements.tombstoned, {"session_ids": list(session_ids)}).mappings()
    }
    session_ids = [session_id for session_id in session_ids if session_id not in tombstoned_session_ids]
    if not session_ids:
        return []
    by_session = {"session_ids": session_ids}

    catalogs = {str(row["session_id"]): row for row in connection.execute(statements.catalogs, by_session).mappings()}
    cards = {str(row["session_id"]): row for row in connection.execute(statements.cards, by_session).mappings()}
    storage_rows = {str(row["session_id"]): row for row in connection.execute(statements.storage, by_session).mappings()}
    owner_by_session = {
        str(row["session_id"]): int(row["owner_id"])
        for row in connection.execute(statements.owners, by_session).mappings()
        if row["owner_id"] is not None
    }
    for session_id, row in storage_rows.items():
        if row.get("owner_id") is not None:
            owner_by_session.setdefault(session_id, int(row["owner_id"]))
    missing_launch_owner_ids = [session_id for session_id in catalogs if session_id not in owner_by_session]
    if missing_launch_owner_ids:
        launch_owners_by_session: dict[str, set[int]] = {}
        for row in connection.execute(statements.launch_owners, {"launch_owner_session_ids": missing_launch_owner_ids}).mappings():
            if row["owner_id"] is not None:
                launch_owners_by_session.setdefault(str(row["session_id"]), set()).add(int(row["owner_id"]))
        for session_id, owners in launch_owners_by_session.items():
            if len(owners) == 1:
                owner_by_session.setdefault(session_id, next(iter(owners)))
    missing_console_owner_ids = [
        session_id for session_id, row in catalogs.items() if session_id not in owner_by_session and row.get("origin_kind") == "console"
    ]
    if missing_console_owner_ids:
        keys = [f"console_session_create.v1:{session_id}" for session_id in missing_console_owner_ids]
        for row in connection.execute(statements.console_owners, {"outbox_keys": keys}).mappings():
            if row["owner_id"] is not None:
                owner_by_session[str(row["idempotency_key"]).rsplit(":", 1)[-1]] = int(row["owner_id"])
    for session_id, row in storage_rows.items():
        catalogs[session_id] = _merge_storage_catalog_row(row, catalogs.get(session_id))
        cards[session_id] = _storage_card_compat_row(row)
    # `source_revision` is the newest raw commit the render is expected to cover,
    # so it is read only from raw objects that carry a live render object. A
    # raw-only envelope (Cursor's transcript projection) declares that it has no
    # render to attach; counting its commit would call the render "behind" a
    # source it never covers, permanently. `last_append_at` still sees every
    # append: that is when bytes arrived, whatever renders them.
    raw_transcript_by_session = _raw_transcript_heads(connection, session_ids)
    current_render_ids = [
        str(row["current_render_generation"]) for row in storage_rows.values() if row.get("current_render_generation") is not None
    ]
    render_revision_by_generation = {
        str(row["generation_id"]): int(row["commit_seq"])
        for row in connection.execute(statements.render_revisions, {"render_generation_ids": current_render_ids}).mappings()
    }
    runtime_by_session: dict[str, Any] = {}
    for row in connection.execute(statements.runtime, by_session).mappings():
        runtime_by_session.setdefault(str(row["session_id"]), row)
    readiness_by_session = {
        str(row["session_id"]): row
        for row in connection.execute(statements.readiness, by_session).mappings()
        if _as_aware_utc(row["expires_at"]) is None or _as_aware_utc(row["expires_at"]) > observed_at
    }
    pending_interaction_by_session: dict[str, Any] = {}
    for row in connection.execute(statements.pending_interactions, {**by_session, "observed_at": observed_at}).mappings():
        pending_interaction_by_session.setdefault(str(row["session_id"]), row)

    device_ids = {str(row.get("device_id") or "").strip() for row in catalogs.values() if str(row.get("device_id") or "").strip()}
    heartbeat_by_device: dict[str, Any] = {}
    if device_ids:
        # A machine can accumulate tens of thousands of heartbeat receipts.
        # Fetching all of them and retaining the first row made every timeline
        # snapshot proportional to heartbeat history and triggered an SSE retry
        # storm once the query crossed the catalog client's deadline. Resolve
        # the latest timestamp and deterministic id tie-break inside SQLite so
        # the response remains bounded to one row per requested device.
        # One index seek per device: the newest receipt, id breaking ties, read
        # backwards off (device_id, received_at) with rowid as its last key.
        # GROUP BY device_id with max(received_at) walked every index entry
        # for the requested devices instead, ~180k for one busy machine on the
        # dogfood catalog, 21 ms of every timeline read.
        for device_id in sorted(device_ids):
            row = connection.execute(statements.latest_heartbeat, {"device_id": device_id}).mappings().first()
            if row is not None:
                heartbeat_by_device[str(row["device_id"])] = row

    thread_rows = list(connection.execute(statements.threads, by_session).mappings())
    threads_by_session: dict[str, list[Any]] = {}
    for row in thread_rows:
        threads_by_session.setdefault(str(row["session_id"]), []).append(row)
    primary_by_session: dict[str, Any] = {}
    for session_id, rows in threads_by_session.items():
        requested = catalogs.get(session_id, {}).get("primary_thread_id")
        primary_by_session[session_id] = next(
            (row for row in rows if requested is not None and str(row["id"]) == str(requested)),
            next((row for row in rows if int(row["is_primary"] or 0) == 1), rows[0]),
        )

    thread_ids = [str(row["id"]) for row in primary_by_session.values()]
    latest_run_by_thread: dict[str, Any] = {}
    if thread_ids:
        for row in connection.execute(statements.runs, {"thread_ids": thread_ids}).mappings():
            latest_run_by_thread.setdefault(str(row["thread_id"]), row)
    run_ids = [str(row["id"]) for row in latest_run_by_thread.values()]
    connections_by_run: dict[str, list[Any]] = {}
    if run_ids:
        for row in connection.execute(statements.connections, {"run_ids": run_ids}).mappings():
            connections_by_run.setdefault(str(row["run_id"]), []).append(row)

    console_turn_by_session: dict[str, Any] = {}
    turn_priority = {"queued": 1, "starting": 2, "active": 3, "draining": 4}
    for row in connection.execute(statements.console_turns, by_session).mappings():
        session_id = str(row["session_id"])
        current = console_turn_by_session.get(session_id)
        if current is None or turn_priority[str(row["state"])] > turn_priority[str(current["state"])]:
            console_turn_by_session[session_id] = row

    console_session_ids = [
        session_id
        for session_id in session_ids
        if (
            str(catalogs.get(session_id, {}).get("origin_kind") or "").strip().lower() == "console"
            or catalogs.get(session_id, {}).get("last_console_result_at") is not None
            or session_id in console_turn_by_session
            or (
                (primary_thread := primary_by_session.get(session_id)) is not None
                and (latest_run := latest_run_by_thread.get(str(primary_thread["id"]))) is not None
                and str(latest_run.get("launch_origin") or "") == "console_turn"
            )
        )
    ]
    console_prompt_by_session: dict[str, str] = {}
    if console_session_ids:
        for row in connection.execute(statements.console_prompts, {"console_session_ids": console_session_ids}).mappings():
            prompt = str(row["console_prompt_preview"] or "").strip()
            if prompt:
                console_prompt_by_session[str(row["session_id"])] = _truncate_utf8(prompt, 2_000)

    control_leases_by_session: dict[str, list[Any]] = {}
    live_preview_by_session: dict[str, Any] = {}
    if not compact:
        for row in connection.execute(statements.control_leases, by_session).mappings():
            control_leases_by_session.setdefault(str(row["session_id"]), []).append(row)
        live_preview_by_session = {
            str(row["session_id"]): row for row in connection.execute(statements.live_previews, by_session).mappings()
        }

    provider_alias_by_thread: dict[str, Any] = {}
    source_alias_by_thread: dict[str, Any] = {}
    ever_managed_threads: set[str] = set()
    if thread_ids:
        for row in connection.execute(statements.aliases, {"thread_ids": thread_ids}).mappings():
            target = provider_alias_by_thread if row["alias_kind"] == "provider_session_id" else source_alias_by_thread
            if row["alias_kind"] in {"provider_session_id", "source_path"}:
                target.setdefault(str(row["thread_id"]), row)
        if not compact:
            ever_managed_threads = {str(row[0]) for row in connection.execute(statements.ever_managed_threads, {"thread_ids": thread_ids})}

    runtime_meta_by_session: dict[str, dict[str, Any]] = {}
    for row in connection.execute(statements.runtime_meta, by_session).mappings():
        try:
            decoded = json.loads(row["value_json"])
        except (TypeError, ValueError, json.JSONDecodeError):
            continue
        if isinstance(decoded, dict):
            runtime_meta_by_session[str(row["session_id"])] = decoded

    if not compact:
        provider_facts_by_session = _latest_provider_facts_by_session(connection, session_ids=session_ids)
    else:
        open_compact_session_ids = []
        for sid in session_ids:
            catalog_row = catalogs.get(sid)
            if catalog_row is None:
                continue
            primary_thread = primary_by_session.get(sid)
            tid = str(primary_thread["id"]) if primary_thread is not None else None
            latest_run = latest_run_by_thread.get(tid) if tid is not None else None
            rid = str(latest_run["id"]) if latest_run is not None else None
            if (
                catalog_row.get("ended_at") is None
                or (latest_run is not None and latest_run.get("ended_at") is None)
                or (latest_run is not None and str(latest_run.get("launch_origin") or "") == "console_turn")
                or bool(connections_by_run.get(rid))
            ):
                open_compact_session_ids.append(sid)
        provider_facts_by_session = _latest_provider_facts_by_session(
            connection,
            session_ids=open_compact_session_ids,
            limits=_COMPACT_DELEGATION_PROVIDER_FACT_LIMITS,
        )

    result: list[dict[str, Any]] = []
    continuation_lineage_by_session = _resolve_continuation_lineages(
        connection,
        session_ids=session_ids,
        primary_by_session=primary_by_session,
        catalogs=catalogs,
        storage_rows=storage_rows,
    )
    for session_id in session_ids:
        catalog = catalogs.get(session_id)
        card = cards.get(session_id)
        if catalog is None:
            continue
        primary_thread = primary_by_session.get(session_id)
        thread_id = str(primary_thread["id"]) if primary_thread is not None else None
        latest_run = latest_run_by_thread.get(thread_id) if thread_id is not None else None
        run_id = str(latest_run["id"]) if latest_run is not None else None
        result.append(
            {
                "owner_id": owner_by_session.get(session_id),
                "catalog": _row_dto(catalog, fields=_CATALOG_FIELDS, text_limits=_CATALOG_TEXT_LIMITS),
                "card": _row_dto(card, fields=_CARD_FIELDS, text_limits=_CARD_TEXT_LIMITS),
                "continuation_lineage": continuation_lineage_by_session.get(session_id),
                "transcript_coordinates": (
                    {
                        "source_revision": (
                            int(raw_transcript_by_session[session_id]["source_revision"])
                            if raw_transcript_by_session.get(session_id, {}).get("source_revision") is not None
                            else None
                        ),
                        "durable_revision": int(storage_rows[session_id]["commit_seq"]),
                        "transcript_revision": int(storage_rows[session_id]["transcript_revision"] or 0),
                        "render_revision": render_revision_by_generation.get(str(storage_rows[session_id]["current_render_generation"])),
                        "last_append_at": _encode_datetime(raw_transcript_by_session[session_id]["last_append_at"])
                        if session_id in raw_transcript_by_session
                        else None,
                    }
                    if session_id in storage_rows
                    else None
                ),
                "runtime": _runtime_dto(runtime_by_session.get(session_id), compact=compact),
                "pending_interaction": (
                    _interaction_dto(SimpleNamespace(**pending_interaction_by_session[session_id]))
                    if session_id in pending_interaction_by_session
                    else None
                ),
                "machine_heartbeat": _row_dto(
                    heartbeat_by_device.get(str(catalog.get("device_id") or "")),
                    fields=frozenset({"device_id", "received_at", "is_offline"}),
                ),
                "readiness": _row_dto(
                    readiness_by_session.get(session_id),
                    fields=_READINESS_FIELDS,
                    text_limits={"error_message": 256},
                ),
                "primary_thread": _row_dto(primary_thread, fields=_THREAD_FIELDS),
                "latest_run": _row_dto(latest_run, fields=_RUN_FIELDS, text_limits=_RUN_TEXT_LIMITS),
                "connections": [
                    _row_dto(row, fields=_CONNECTION_FIELDS, text_limits=_CONNECTION_TEXT_LIMITS)
                    for row in _bounded_connections(connections_by_run.get(run_id, []), observed_at=observed_at)
                ],
                "console_prompt_preview": console_prompt_by_session.get(session_id),
                "latest_console_turn": _row_dto(
                    console_turn_by_session.get(session_id),
                    fields=frozenset({"id", "session_id", "thread_id", "run_id", "state", "origin", "created_at", "updated_at"}),
                ),
                "runtime_meta": runtime_meta_by_session.get(session_id),
                **(
                    {
                        "control_leases": [
                            _row_dto(row, fields=_CONTROL_LEASE_FIELDS, text_limits=_CONTROL_LEASE_TEXT_LIMITS)
                            for row in control_leases_by_session.get(session_id, [])
                        ],
                        "live_preview": _row_dto(
                            live_preview_by_session.get(session_id),
                            fields=_LIVE_PREVIEW_FIELDS,
                            text_limits=_LIVE_PREVIEW_TEXT_LIMITS,
                        ),
                        "provider_facts": [
                            *provider_facts_by_session.get(session_id, []),
                            *runtime_failure_facts(runtime_meta_by_session.get(session_id)),
                        ],
                    }
                    if not compact
                    else (
                        {"provider_facts": facts}
                        if (
                            facts := [
                                *provider_facts_by_session.get(session_id, []),
                                *runtime_failure_facts(runtime_meta_by_session.get(session_id)),
                            ]
                        )
                        else {}
                    )
                ),
                "provider_alias": (
                    _truncate_utf8(str(provider_alias_by_thread[thread_id]["alias_value"]), 512)
                    if not compact and thread_id in provider_alias_by_thread
                    else None
                ),
                "resume": (
                    {
                        "provider_session_id": (
                            _truncate_utf8(str(provider_alias_by_thread[thread_id]["alias_value"]), 512)
                            if thread_id in provider_alias_by_thread
                            else None
                        ),
                        "source_path": (
                            _truncate_utf8(str(source_alias_by_thread[thread_id]["alias_value"]), 4096)
                            if thread_id in source_alias_by_thread
                            else None
                        ),
                        "ever_managed": thread_id in ever_managed_threads if not compact else False,
                    }
                    if thread_id is not None
                    else None
                ),
            }
        )
    return result


_CATALOG_TEXT_LIMITS = {
    # JSON (storage_v2.turn_state); bounded at the source, never cut here.
    "turn_state": 65_536,
    "provider": 64,
    "environment": 32,
    "project": 255,
    "device_id": 255,
    "device_name": 255,
    "cwd": 512,
    "git_repo": 512,
    "git_branch": 255,
    "summary": 768,
    "summary_title": 255,
    "anchor_title": 255,
    "title_last_error": 128,
    "first_user_message_preview": 384,
}
_CARD_TEXT_LIMITS = {
    "summary_title": 255,
    "first_user_message_preview": 384,
    "archive_state": 32,
    "origin_kind": 64,
    "launch_actor": 32,
    "launch_surface": 32,
}

_CATALOG_FIELDS = frozenset(
    {
        "session_id",
        "provider",
        "environment",
        "project",
        "device_id",
        "device_name",
        "cwd",
        "git_repo",
        "git_branch",
        "started_at",
        "ended_at",
        "closed_at",
        "close_reason",
        "last_activity_at",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "summary",
        "summary_title",
        "anchor_title",
        "anchor_title_source",
        "title_retry_at",
        "title_last_error",
        "first_user_message_preview",
        "transcript_revision",
        "summary_revision",
        "last_console_result_at",
        "last_console_result_outcome",
        "last_read_at",
        "done_at",
        "last_user_input_at",
        "turn_state",
        "primary_thread_id",
        "notification_muted",
        "origin_kind",
        "hidden_from_default_timeline",
        "user_hidden_from_timeline",
        "user_hidden_at",
        "launch_actor",
        "launch_surface",
        "permission_mode",
        # Callers deciding what a session may do need to know whether the
        # posture above was recorded or merely defaulted.
        "permission_mode_source",
    }
)
_CARD_FIELDS = frozenset(
    {
        "session_id",
        "last_activity_at",
        "summary_title",
        "first_user_message_preview",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "transcript_revision",
        "archive_state",
    }
)
_RUNTIME_FIELDS = frozenset(
    {
        "runtime_key",
        "session_id",
        "thread_id",
        "run_id",
        "provider",
        "device_id",
        "phase",
        "phase_source",
        "active_tool",
        "phase_started_at",
        "execution_started_at",
        "last_runtime_signal_at",
        "last_progress_at",
        "last_live_at",
        # What the activity lease reads when the provider has gone quiet: a
        # hook provider states its phase once and says nothing for the length
        # of a tool call, so the observation above ages while the session runs.
        "last_asserted_at",
        "timeline_anchor_at",
        "freshness_expires_at",
        "terminal_state",
        "terminal_reason",
        "terminal_source",
        "terminal_at",
        "pending_interaction_id",
        "pending_interaction_kind",
        "pending_interaction_opened_at",
        "pending_interaction_updated_at",
        "pending_interaction_projection_json",
        "pending_interaction_can_respond",
        "runtime_version",
        "updated_at",
    }
)
_READINESS_FIELDS = frozenset(
    {
        "session_id",
        "owner_id",
        "client_request_id",
        "provider",
        "device_id",
        "machine_id",
        "project",
        "execution_lifetime",
        "state",
        "command_id",
        "error_code",
        "error_message",
        "expires_at",
        "created_at",
        "updated_at",
    }
)
_THREAD_FIELDS = frozenset(
    {
        "id",
        "session_id",
        "provider",
        "device_id",
        "cwd",
        "provider_config_json",
        "parent_thread_id",
        "parent_session_id",
        "parent_event_id",
        "branch_kind",
        "origin_kind",
        "hidden_from_default_timeline",
        "is_primary",
        "created_at",
        "updated_at",
    }
)
_RUN_FIELDS = frozenset(
    {
        "id",
        "thread_id",
        "provider",
        "host_id",
        "boot_id",
        "pid",
        "process_start_time",
        "cwd",
        "launch_origin",
        "started_at",
        "ended_at",
        "exit_status",
    }
)
_CONNECTION_FIELDS = frozenset(
    {
        "id",
        "run_id",
        "adapter_connection_id",
        "lease_generation",
        "control_plane",
        "acquisition_kind",
        "state",
        "device_id",
        "can_send_input",
        "can_interrupt",
        "can_terminate",
        "can_tail_output",
        "can_resume",
        "acquired_at",
        "released_at",
        "last_health_at",
    }
)
_CONTROL_LEASE_FIELDS = frozenset(
    {
        "id",
        "session_id",
        "provider",
        "device_id",
        "machine_id",
        "state",
        "sequence",
        "heartbeat_at",
        "payload_json",
        "updated_at",
    }
)
_LIVE_PREVIEW_FIELDS = frozenset(
    {
        "session_id",
        "thread_id",
        "turn_key",
        "seq",
        "preview_text",
        "provisional_cursor",
        "provisional_complete",
        "event_origin",
        "preview_observed_at",
        "preview_updated_at",
        "source",
        "last_observation_id",
        "superseded_at",
    }
)
_RUNTIME_TEXT_LIMITS = {
    "runtime_key": 255,
    "provider": 64,
    "device_id": 255,
    "phase": 32,
    "phase_source": 32,
    "active_tool": 128,
    "terminal_state": 32,
    "terminal_reason": 64,
    "terminal_source": 64,
    "pending_interaction_id": 255,
    "pending_interaction_kind": 32,
}
_RUN_TEXT_LIMITS = {
    "provider": 64,
    "host_id": 255,
    "boot_id": 64,
    "cwd": 512,
    "launch_origin": 32,
    "exit_status": 64,
}
_CONNECTION_TEXT_LIMITS = {
    "control_plane": 64,
    "acquisition_kind": 32,
    "state": 32,
    "device_id": 255,
}
_CONTROL_LEASE_TEXT_LIMITS = {
    "provider": 64,
    "device_id": 255,
    "machine_id": 255,
    "state": 32,
    "payload_json": 2048,
}
_LIVE_PREVIEW_TEXT_LIMITS = {
    "thread_id": 255,
    "turn_key": 512,
    "preview_text": 8_192,
    "provisional_cursor": 512,
    "event_origin": 32,
    "source": 128,
    "last_observation_id": 512,
}


def _row_dto(
    row,
    *,
    fields: frozenset[str] | None = None,
    text_limits: dict[str, int] | None = None,
) -> dict[str, Any] | None:
    if row is None:
        return None
    limits = text_limits or {}
    result: dict[str, Any] = {}
    for key, value in row.items():
        if fields is not None and key not in fields:
            continue
        if isinstance(value, datetime):
            result[key] = _encode_datetime(value)
        elif isinstance(value, UUID):
            result[key] = str(value)
        elif isinstance(value, str):
            result[key] = _truncate_utf8(value, limits.get(key, 255))
        else:
            result[key] = value
    return result


def _machine_health_heartbeat_dto(row) -> dict[str, Any]:
    result = _row_dto(row, fields=_MACHINE_HEALTH_HEARTBEAT_FIELDS)
    assert result is not None
    raw = _decode_json_object(row.get("raw_json"))
    projected_raw = {key: raw[key] for key in _MACHINE_HEALTH_RAW_FIELDS if key in raw}
    encoded_raw = json.dumps(projected_raw, separators=(",", ":"), sort_keys=True)
    if len(encoded_raw.encode("utf-8")) > _MACHINE_HEALTH_RAW_MAX_BYTES:
        projected_raw.pop("archive_backlog", None)
        encoded_raw = json.dumps(projected_raw, separators=(",", ":"), sort_keys=True)
    if len(encoded_raw.encode("utf-8")) > _MACHINE_HEALTH_RAW_MAX_BYTES:
        projected_raw["history_import"] = {"state": "unavailable"}
        encoded_raw = json.dumps(projected_raw, separators=(",", ":"), sort_keys=True)
    if len(encoded_raw.encode("utf-8")) > _MACHINE_HEALTH_RAW_MAX_BYTES:
        encoded_raw = "{}"
    assert len(encoded_raw.encode("utf-8")) <= _MACHINE_HEALTH_RAW_MAX_BYTES
    result["raw_json"] = encoded_raw
    return result


def _runtime_dto(row, *, compact: bool) -> dict[str, Any] | None:
    result = _row_dto(row, fields=_RUNTIME_FIELDS, text_limits=_RUNTIME_TEXT_LIMITS)
    if result is not None:
        result["pending_interaction_projection_json"] = _bounded_pause_projection(
            result.get("pending_interaction_projection_json"),
            compact=compact,
        )
    return result


def _bounded_pause_projection(value: object, *, compact: bool) -> dict[str, Any] | None:
    if not isinstance(value, dict):
        return None
    result: dict[str, Any] = {}
    string_limits = {
        "id": 128,
        "request_key": 255,
        "session_id": 64,
        "runtime_key": 255,
        "kind": 64,
        "status": 32,
        "provider": 64,
        "title": 96 if compact else 160,
        "summary": 128 if compact else 256,
        "tool_name": 128,
        "occurred_at": 64,
        "last_seen_at": 64,
        "resolved_at": 64,
        "expires_at": 64,
    }
    for key, maximum in string_limits.items():
        raw = value.get(key)
        result[key] = _truncate_utf8(str(raw), maximum) if raw is not None else None
    result["can_respond"] = bool(value.get("can_respond"))
    questions: list[dict[str, Any]] = []
    for raw_question in value.get("questions", [])[:3] if isinstance(value.get("questions"), list) else []:
        if not isinstance(raw_question, dict):
            continue
        options: list[dict[str, str | None]] = []
        for raw_option in raw_question.get("options", [])[:4] if isinstance(raw_question.get("options"), list) else []:
            if not isinstance(raw_option, dict):
                continue
            options.append(
                {
                    "label": _truncate_utf8(str(raw_option.get("label") or ""), 32 if compact else 48),
                    "description": (
                        _truncate_utf8(
                            str(raw_option["description"]),
                            32 if compact else 64,
                        )
                        if raw_option.get("description")
                        else None
                    ),
                    "value": (
                        _truncate_utf8(str(raw_option["value"]), 32 if compact else 48) if raw_option.get("value") is not None else None
                    ),
                }
            )
        questions.append(
            {
                "id": _truncate_utf8(str(raw_question.get("id") or ""), 128),
                "header": (_truncate_utf8(str(raw_question["header"]), 48 if compact else 64) if raw_question.get("header") else None),
                "question": _truncate_utf8(
                    str(raw_question.get("question") or "Answer required"),
                    128 if compact else 192,
                ),
                "multi_select": bool(raw_question.get("multi_select")),
                "options": options,
            }
        )
    result["questions"] = questions
    return result


def _bounded_connections(rows: list[Any], *, observed_at: datetime) -> list[Any]:
    state_priority = {"attached": 5, "degraded": 4, "detached": 3, "released": 2, "ended": 1}

    def key(row) -> tuple[Any, ...]:
        state = str(row["state"] or "")
        last_health = _as_aware_utc(row["last_health_at"])
        if state in {"attached", "degraded"} and (last_health is None or observed_at - last_health > _CONTROL_LEASE_TTL):
            state = "detached"
        capabilities = sum(bool(row[field]) for field in ("can_send_input", "can_interrupt", "can_terminate", "can_tail_output"))
        return (
            state_priority.get(state, 0),
            capabilities,
            last_health or datetime.min.replace(tzinfo=UTC),
            int(row["id"] or 0),
        )

    return sorted(rows, key=key, reverse=True)[:SESSION_CONNECTION_LIMIT]


def _truncate_utf8(value: str, maximum_bytes: int) -> str:
    encoded = value.encode("utf-8")
    if len(encoded) <= maximum_bytes:
        return value
    return encoded[:maximum_bytes].decode("utf-8", errors="ignore")


def _heartbeat_request_sha256(
    *,
    heartbeat: dict[str, Any],
    managed_leases: list[dict[str, Any]],
    managed_leases_present: bool,
    owner_id: int | None,
) -> str:
    payload = {
        "heartbeat": _jsonable_catalog_value(heartbeat),
        "managed_leases": _jsonable_catalog_value(managed_leases),
        "managed_leases_present": managed_leases_present,
        "owner_id": owner_id,
    }
    encoded = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def _jsonable_catalog_value(value: Any) -> Any:
    if isinstance(value, datetime):
        return _encode_datetime(value)
    if isinstance(value, UUID):
        return str(value)
    if isinstance(value, dict):
        return {str(key): _jsonable_catalog_value(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_jsonable_catalog_value(item) for item in value]
    return value


def _decode_json_object(value: object) -> dict[str, Any]:
    if value is None:
        return {}
    if isinstance(value, dict):
        return dict(value)
    try:
        decoded = json.loads(str(value or "{}"))
    except json.JSONDecodeError as exc:
        raise RuntimeError("catalog receipt JSON is invalid") from exc
    if decoded is None:
        return {}
    if not isinstance(decoded, dict):
        raise RuntimeError("catalog receipt JSON is not an object")
    return decoded


def _live_control_grant_payload(grant: Any) -> dict[str, Any]:
    return {
        "connection_id": grant.connection_id,
        "catalog_connection_id": int(grant.catalog_connection_id),
        "run_id": str(grant.run_id),
        "lease_generation": str(grant.lease_generation),
        "identity_source": str(grant.identity_source),
    }


def _stored_live_control_grant_matches(stored: dict[str, Any], current: dict[str, Any]) -> bool:
    connection_id = stored.get("connection_id")
    catalog_connection_id = stored.get("catalog_connection_id")
    identity_source = str(stored.get("identity_source") or "").strip()
    if catalog_connection_id is None and isinstance(connection_id, int):
        catalog_connection_id = connection_id
        identity_source = "legacy_synthetic"
    return bool(
        isinstance(catalog_connection_id, int)
        and catalog_connection_id == current["catalog_connection_id"]
        and str(connection_id) == str(current["connection_id"])
        and str(stored.get("run_id") or "") == current["run_id"]
        and str(stored.get("lease_generation") or "") == current["lease_generation"]
        and identity_source == current["identity_source"]
    )


def _non_negative_int(value: object, field: str) -> int:
    if type(value) is not int or value < 0:
        raise ValueError(f"{field} must be a non-negative integer")
    return value


def _source_epoch_dto(row) -> dict[str, Any]:
    return {
        "source_epoch": str(row["source_epoch"]),
        "tenant_id": str(row["tenant_id"]),
        "machine_id": str(row["machine_id"]),
        "provider": str(row["provider"]),
        "opaque_source_id": str(row["opaque_source_id"]),
        "range_kind": str(row["range_kind"]),
        "state": str(row["state"]),
        "predecessor_source_epoch": row["predecessor_source_epoch"],
        "replaced_by_source_epoch": row["replaced_by_source_epoch"],
        "accepted_through": str(int(row["accepted_through"])),
        "object_count": int(row["object_count"]),
        "commit_seq": str(row["commit_seq"]),
        "closed_commit_seq": str(row["closed_commit_seq"]) if row["closed_commit_seq"] is not None else None,
        "opened_at": _encode_datetime(row["opened_at"]),
        "closed_at": _encode_datetime(row["closed_at"]),
        "close_reason": row["close_reason"],
    }


def _raw_object_receipt(row) -> dict[str, object]:
    missing = tuple(json.loads(str(row["missing_media_hashes_json"] or "[]")))
    return DurableReceipt(
        envelope_id=str(row["envelope_id"]),
        object_hash=str(row["object_hash"]),
        commit_seq=int(row["commit_seq"]),
        render_state=str(row["render_state"]),
        media_state=str(row["media_state"]),
        missing_media_hashes=missing,
    ).as_wire()


def _raw_object_manifest_dto(row) -> dict[str, Any]:
    return {
        "envelope_id": str(row["envelope_id"]),
        "tenant_id": str(row["tenant_id"]),
        "session_id": str(row["session_id"]),
        "machine_id": str(row["machine_id"]),
        "provider": str(row["provider"]),
        "opaque_source_id": str(row["opaque_source_id"]),
        "source_epoch": str(row["source_epoch"]),
        "range_kind": str(row["range_kind"]),
        "range_start": str(int(row["range_start"])),
        "range_end": str(int(row["range_end"])),
        "record_count": int(row["record_count"]),
        "object_hash": str(row["object_hash"]),
        "payload_hash": str(row["payload_hash"]),
        "object_path": str(row["object_path"]),
        "uncompressed_size": int(row["uncompressed_size"]),
        "compressed_size": int(row["compressed_size"]),
        "provenance_kind": str(row["provenance_kind"]),
        "commit_seq": str(row["commit_seq"]),
        "render_state": str(row["render_state"]),
        "media_state": str(row["media_state"]),
        "retired_at": _encode_datetime(row["retired_at"]),
        "retirement_revision": (str(row["retirement_revision"]) if row["retirement_revision"] is not None else None),
    }


def _session_keeps_published_render(connection, session: Mapping[str, Any] | None) -> bool:
    """Whether a session that publishes a render still does, after a render-less commit.

    ``sessions.render_state`` is a session-level fact: ``ready`` means the
    session serves a current render generation, and only a commit that carries
    a manifest (or a repair that restores a generation) publishes one.
    A raw-only commit -- Cursor's ``agent-transcripts`` projection, which must
    never claim render authority over ``store.db`` -- attaches no render and
    withdraws none, so it leaves ``ready`` alone. The exception is a
    replacement epoch that retires the last live render object of the current
    generation in the same transaction: nothing is then published, and
    ``pending`` is the truth.
    """

    if session is None or session["render_state"] != "ready" or session["current_render_generation"] is None:
        return False
    objects = RenderObject.__table__
    generations = RenderGeneration.__table__
    return (
        connection.execute(
            select(objects.c.object_id)
            .select_from(objects.join(generations, generations.c.generation_id == objects.c.generation_id))
            .where(
                objects.c.generation_id == session["current_render_generation"],
                generations.c.state == "current",
                objects.c.retired_at.is_(None),
            )
            .limit(1)
        ).first()
        is not None
    )


def _generation_covers(connection, *, session_id: str, candidate: str, current: str) -> bool:
    """Whether `candidate` holds an object for every live native envelope `current` serves.

    A host generation becomes current only when it covers what is served now,
    so a generation that a revision bump started serves nothing partial.
    Legacy-imported envelopes do not count: a session that has native raw
    serves the native re-ship, which replaces the legacy import.
    """
    objects = RenderObject.__table__
    raw = LiveRawObject.__table__
    held = objects.alias("held")
    missing = connection.execute(
        select(objects.c.source_envelope_id)
        .where(
            objects.c.session_id == session_id,
            objects.c.generation_id == current,
            objects.c.retired_at.is_(None),
            objects.c.source_envelope_id.in_(
                select(raw.c.envelope_id).where(
                    raw.c.session_id == session_id, raw.c.retired_at.is_(None), raw.c.provenance_kind == "native"
                )
            ),
            ~select(held.c.object_id)
            .where(
                held.c.generation_id == candidate,
                held.c.source_envelope_id == objects.c.source_envelope_id,
                held.c.retired_at.is_(None),
            )
            .exists(),
        )
        .limit(1)
    ).first()
    return missing is None


def _promote_generation_if_covering(
    connection,
    *,
    session_id: str,
    candidate: str,
    commit_seq: int,
    commit_time: datetime,
) -> bool:
    """Make `candidate` the session's current generation if it covers the current one."""
    generation = RenderGeneration.__table__
    sessions = StorageSession.__table__
    current = connection.execute(select(sessions.c.current_render_generation).where(sessions.c.session_id == session_id)).scalar()
    if current is not None and str(current) == candidate:
        return True
    if current is not None and not _generation_covers(connection, session_id=session_id, candidate=candidate, current=str(current)):
        return False
    connection.execute(
        update(generation)
        .where(generation.c.session_id == session_id, generation.c.generation_id != candidate, generation.c.state == "current")
        .values(state="superseded", superseded_at=commit_time, commit_seq=commit_seq, updated_at=commit_time)
    )
    _recompute_render_generation_projection(
        connection, session_id=session_id, generation_id=candidate, commit_seq=commit_seq, commit_time=commit_time
    )
    connection.execute(update(sessions).where(sessions.c.session_id == session_id).values(render_state="ready"))
    return True


def _advance_transcript_revision(connection, *, session_ids: Iterable[str], commit_seq: int) -> None:
    """Record that what these sessions' transcript rows show changed at `commit_seq`.

    `storage_sessions.transcript_revision` is the one coordinate a client
    compares to decide whether the rows it holds are older than the server's
    (control-plane spec transcript-revision-sync.md). Every write that changes
    a served row or its decoration (render objects, provider facts, input
    links, media) calls this in the same transaction, so a read only ever sees
    it rise. Runtime, title and read-state writes never do: they would make
    every open page re-read its transcript.
    """
    ids = sorted({str(session_id) for session_id in session_ids})
    if not ids:
        return
    sessions = StorageSession.__table__
    connection.execute(
        update(sessions)
        .where(sessions.c.session_id.in_(ids), sessions.c.transcript_revision < commit_seq)
        .values(transcript_revision=commit_seq)
    )


def _fold_generation_turn_state(rows: Iterable[Any]) -> dict[str, Any]:
    """Fold every object's turn tail in transcript order (storage_v2.turn_state).

    ``through`` records the last folded order key, so an ingest commit can tell
    an object that lands before what it already folded and refold instead.
    """

    ordered = sorted(
        (row for row in rows if int(row["event_count"]) > 0 and row["first_order_key"] is not None),
        key=lambda row: tuple(json.loads(str(row["first_order_key"]))),
    )
    state = fold_turn_tails(decode_turn_json(row["turn_tail"]) for row in ordered)
    through = None
    for row in ordered:
        if row["last_order_key"] is not None:
            through = _maximum_order_key(through, row["last_order_key"])
    state["through"] = through
    return state


def _recompute_render_generation_projection(
    connection,
    *,
    session_id: str,
    generation_id: str,
    commit_seq: int,
    commit_time: datetime,
    reset_derived_title: bool = False,
    semantic_projection_version: int | None = None,
) -> None:
    """Rebuild bounded heads after the rare source-epoch replacement path."""

    generation = RenderGeneration.__table__
    objects = RenderObject.__table__
    sessions = StorageSession.__table__
    rows = list(
        connection.execute(
            select(objects).where(
                objects.c.session_id == session_id,
                objects.c.generation_id == generation_id,
                objects.c.retired_at.is_(None),
            )
        )
        .mappings()
        .all()
    )
    first_order = None
    last_order = None
    first_preview_row = None
    last_preview_row = None
    for row in rows:
        first_order = _minimum_order_key(first_order, row["first_order_key"])
        last_order = _maximum_order_key(last_order, row["last_order_key"])
        if (
            row["first_user_message_preview"] is not None
            and row["first_order_key"] is not None
            and (
                first_preview_row is None
                or tuple(json.loads(str(row["first_order_key"]))) < tuple(json.loads(str(first_preview_row["first_order_key"])))
            )
        ):
            first_preview_row = row
        if (
            row["last_visible_text_preview"] is not None
            and row["last_order_key"] is not None
            and (
                last_preview_row is None
                or tuple(json.loads(str(row["last_order_key"]))) > tuple(json.loads(str(last_preview_row["last_order_key"])))
            )
        ):
            last_preview_row = row
    source_ids = sorted(str(row["source_envelope_id"]) for row in rows)
    source_chain_hash = hashlib.sha256(
        b"longhouse-render-source-set-v1\0" + b"".join(bytes.fromhex(value) for value in source_ids)
    ).hexdigest()
    generation_values = {
        "state": "current",
        "source_chain_hash": source_chain_hash,
        "object_count": len(rows),
        "event_count": sum(int(row["event_count"]) for row in rows),
        "first_order_key": first_order,
        "last_order_key": last_order,
        "commit_seq": commit_seq,
        "updated_at": commit_time,
    }
    connection.execute(update(generation).where(generation.c.generation_id == generation_id).values(**generation_values))
    _advance_transcript_revision(connection, session_ids=(session_id,), commit_seq=commit_seq)
    session_row = connection.execute(select(sessions).where(sessions.c.session_id == session_id)).mappings().first()
    projection_values: dict[str, Any] = {
        "current_render_generation": generation_id,
        "user_messages": sum(int(row["user_messages"]) for row in rows),
        "assistant_messages": sum(int(row["assistant_messages"]) for row in rows),
        "tool_calls": sum(int(row["tool_calls"]) for row in rows),
        "semantic_projection_version": (
            semantic_projection_version
            if semantic_projection_version is not None
            else min((int(row["semantic_projection_version"] or 0) for row in rows), default=0)
        ),
        "summary_title": func.coalesce(
            sessions.c.summary_title,
            sanitize_timeline_title(
                str(first_preview_row["first_user_message_preview"]) if first_preview_row is not None else None,
                max_words=6,
            ),
        ),
        "first_user_message_preview": (str(first_preview_row["first_user_message_preview"]) if first_preview_row is not None else None),
        # From the same object as the preview, so title input and preview agree.
        "title_source_text": (first_preview_row["first_user_message_title_source"] if first_preview_row is not None else None),
        "last_visible_text_preview": (str(last_preview_row["last_visible_text_preview"]) if last_preview_row is not None else None),
        "turn_state": encode_turn_json(_fold_generation_turn_state(rows)),
    }
    reset_title = bool(
        reset_derived_title
        and session_row is not None
        and _semantic_title_needs_reset(
            old_first_preview=session_row["first_user_message_preview"],
            old_summary_title=session_row["summary_title"],
            old_anchor_title=session_row["anchor_title"],
            new_first_preview=projection_values["first_user_message_preview"],
        )
    )
    if reset_title:
        # A pre-semantic title may have been generated from a provider-local
        # command. Clear both the drifting summary and its frozen headline so
        # the normal title reconciler can regenerate from the recovered first
        # conversational prompt. There is no user-editable title field here;
        # anchor_title is the write-once AI projection.
        projection_values.update(
            {
                "summary_title": sanitize_timeline_title(
                    str(projection_values["first_user_message_preview"] or ""),
                    max_words=6,
                ),
                "anchor_title": None,
                "title_retry_at": commit_time,
                "title_last_error": None,
            }
        )
    connection.execute(update(sessions).where(sessions.c.session_id == session_id).values(**projection_values))
    if reset_title:
        connection.execute(
            update(LiveSessionCatalog.__table__)
            .where(LiveSessionCatalog.__table__.c.session_id == session_id)
            .values(
                summary_title=None,
                anchor_title=None,
                title_retry_at=commit_time,
                title_last_error=None,
                first_user_message_preview=projection_values["first_user_message_preview"],
                last_visible_text_preview=projection_values["last_visible_text_preview"],
                user_messages=projection_values["user_messages"],
                assistant_messages=projection_values["assistant_messages"],
                tool_calls=projection_values["tool_calls"],
                updated_at=commit_time,
            )
        )
        connection.execute(
            update(LiveTimelineCard.__table__)
            .where(LiveTimelineCard.__table__.c.session_id == session_id)
            .values(
                summary_title=None,
                first_user_message_preview=projection_values["first_user_message_preview"],
                last_visible_text_preview=projection_values["last_visible_text_preview"],
                user_messages=projection_values["user_messages"],
                assistant_messages=projection_values["assistant_messages"],
                tool_calls=projection_values["tool_calls"],
                updated_at=commit_time,
            )
        )


def _semantic_title_needs_reset(
    *,
    old_first_preview: object,
    old_summary_title: object,
    old_anchor_title: object,
    new_first_preview: object,
) -> bool:
    """Reset titles when semantic repair removes the entire first-message set.

    Storage-v2 version-zero is also used for unrelated legacy rows. When a
    repaired projection still has a conversational first message, preserve a
    frozen title unless it plainly equals the old fallback or contains native
    control markup. When the repaired projection has no first message at all,
    the old title cannot be justified by semantic content; this also handles
    an LLM title that paraphrased a provider-local control.
    """

    old_first = str(old_first_preview or "").strip()
    new_first = str(new_first_preview or "").strip()
    if not old_first or old_first == new_first:
        return False
    old_fallback = sanitize_title(old_first, max_words=6)
    lowered = old_first.lower()
    old_first_was_control = any(
        marker in lowered
        for marker in (
            "<local-command-caveat>",
            "<local-command-stdout>",
            "<command-name>",
            "<command-message>",
            "<command-args>",
        )
    )
    if not new_first:
        # A control-only session has no replacement preview. The old AI title
        # may be a paraphrase, so comparing strings cannot establish that it
        # is safe to keep. This path only runs while converting a version-zero
        # projection whose complete aggregate now has no semantic prompt.
        return bool(str(old_summary_title or "").strip() or str(old_anchor_title or "").strip())
    if old_fallback and str(old_summary_title or "").strip() == old_fallback:
        return True
    if old_fallback and str(old_anchor_title or "").strip() == old_fallback:
        return True
    return old_first_was_control


def _minimum_order_key(left: object, right: object) -> str | None:
    values = [value for value in (left, right) if value is not None]
    return min(values, key=lambda value: tuple(json.loads(str(value)))) if values else None


def _maximum_order_key(left: object, right: object) -> str | None:
    values = [value for value in (left, right) if value is not None]
    return max(values, key=lambda value: tuple(json.loads(str(value)))) if values else None


def _render_order_columns(first: object, last: object) -> dict[str, object | None]:
    values: dict[str, object | None] = {}
    fields = (
        "order_time_us",
        "machine_id",
        "provider",
        "opaque_source_id",
        "source_epoch",
        "source_position",
        "event_subordinal",
    )
    for prefix, raw in (("first", first), ("last", last)):
        decoded = json.loads(str(raw)) if raw is not None else [None] * len(fields)
        values.update({f"{prefix}_{field}": value for field, value in zip(fields, decoded, strict=True)})
    return values


def _runtime_dependency_dto(row) -> dict[str, Any]:
    return {
        "use_case": str(row["use_case"]),
        "provider": str(row["provider"]),
        "model": str(row["model"]),
        "credential_binding": str(row["credential_binding"]),
        "state": str(row["state"]),
        "incident_id": row["incident_id"],
        "failure_class": row["failure_class"],
        "first_failure_at": _encode_datetime(row["first_failure_at"]),
        "last_failure_at": _encode_datetime(row["last_failure_at"]),
        "next_probe_at": _encode_datetime(row["next_probe_at"]),
        # This is a one-way fingerprint used only to notice credential repair;
        # it is not credential material and cannot be reversed into the key.
        "credential_generation": str(row["credential_generation"]),
        "probe_expires_at": _encode_datetime(row["probe_expires_at"]),
        "last_error": row["last_error"],
        "recovered_at": _encode_datetime(row["recovered_at"]),
        "legacy_repair_version": int(row["legacy_repair_version"] or 0),
        "updated_at": _encode_datetime(row["updated_at"]),
    }


def _storage_session_dto(row) -> dict[str, Any]:
    return {
        "session_id": str(row["session_id"]),
        "tenant_id": str(row["tenant_id"]),
        "owner_id": row["owner_id"],
        "provider": str(row["provider"]),
        "environment": str(row["environment"]),
        "machine_id": str(row["machine_id"]),
        "project": row["project"],
        "cwd": row["cwd"],
        "git_repo": row["git_repo"],
        "git_branch": row["git_branch"],
        "started_at": _encode_datetime(row["started_at"]),
        "last_activity_at": _encode_datetime(row["last_activity_at"]),
        "ended_at": _encode_datetime(row["ended_at"]),
        "user_messages": int(row["user_messages"]),
        "assistant_messages": int(row["assistant_messages"]),
        "tool_calls": int(row["tool_calls"]),
        "summary_title": row["summary_title"],
        "anchor_title": row["anchor_title"],
        "anchor_title_source": row["anchor_title_source"],
        "title_attempt_count": int(row["title_attempt_count"] or 0),
        "title_last_attempt_at": _encode_datetime(row["title_last_attempt_at"]),
        "title_retry_at": _encode_datetime(row["title_retry_at"]),
        "title_last_error": row["title_last_error"],
        "title_dependency_incident_id": row["title_dependency_incident_id"],
        "first_user_message_preview": row["first_user_message_preview"],
        "last_visible_text_preview": row["last_visible_text_preview"],
        "transcript_revision": str(row["transcript_revision"]),
        "semantic_projection_version": int(row["semantic_projection_version"] or 0),
        "current_render_generation": row["current_render_generation"],
        "raw_state": str(row["raw_state"]),
        "render_state": str(row["render_state"]),
        "media_state": str(row["media_state"]),
        "missing_media_hashes": list(json.loads(str(row["missing_media_hashes_json"] or "[]"))),
        "notification_muted": bool(row["notification_muted"]),
        "origin_kind": row["origin_kind"],
        "hidden_from_default_timeline": bool(row["hidden_from_default_timeline"]),
        "user_hidden_from_timeline": bool(row["user_hidden_from_timeline"]),
        "user_hidden_at": _encode_datetime(row["user_hidden_at"]),
        "launch_actor": row["launch_actor"],
        "launch_surface": row["launch_surface"],
        "is_subagent": bool(row["is_subagent"]),
        "subagent_parent_provider_session_id": row["subagent_parent_provider_session_id"],
        "subagent_parent_session_id": row["subagent_parent_session_id"],
        "subagent_parent_tool_call_id": row["subagent_parent_tool_call_id"],
        "subagent_run_id": row["subagent_run_id"],
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "updated_at": _encode_datetime(row["updated_at"]),
    }


def _delete_bounded_live_session_state(connection, *, session_key: str, deleted_at: datetime) -> int:
    threads = LiveSessionThread.__table__
    aliases = LiveSessionThreadAlias.__table__
    runs = LiveSessionRun.__table__
    connections = LiveSessionConnection.__table__
    thread_ids = list(connection.execute(select(threads.c.id).where(threads.c.session_id == session_key)).scalars())
    run_ids = list(connection.execute(select(runs.c.id).where(runs.c.thread_id.in_(thread_ids))).scalars()) if thread_ids else []
    removed = 0
    if run_ids:
        removed += int(connection.execute(delete(connections).where(connections.c.run_id.in_(run_ids))).rowcount or 0)
        removed += int(connection.execute(delete(runs).where(runs.c.id.in_(run_ids))).rowcount or 0)
    if thread_ids:
        removed += int(connection.execute(delete(aliases).where(aliases.c.thread_id.in_(thread_ids))).rowcount or 0)
        removed += int(connection.execute(delete(threads).where(threads.c.id.in_(thread_ids))).rowcount or 0)
    for table in (
        LiveSessionCatalog.__table__,
        LiveTimelineCard.__table__,
        LiveSessionLaunchAttempt.__table__,
        LiveSession.__table__,
        LiveRuntimeState.__table__,
        LiveInteractionRequest.__table__,
        LiveControlLease.__table__,
        LiveLaunchReadiness.__table__,
        LiveSessionLivePreview.__table__,
        LiveMachineControlOperation.__table__,
        # Sent images first, then the sends: both hold what the user typed or attached.
        LiveSessionInputAttachment.__table__,
        LiveSessionInputReceipt.__table__,
    ):
        removed += int(connection.execute(delete(table).where(table.c.session_id == session_key)).rowcount or 0)
    connection.execute(
        update(LiveNotificationClientPresence.__table__)
        .where(LiveNotificationClientPresence.session_id == session_key)
        .values(session_id=None, updated_at=deleted_at)
    )
    connection.execute(
        update(LiveAPNSLiveActivityRegistration.__table__)
        .where(
            LiveAPNSLiveActivityRegistration.session_id == session_key,
            LiveAPNSLiveActivityRegistration.ended_at.is_(None),
        )
        .values(ended_at=deleted_at, updated_at=deleted_at)
    )
    return removed


def _render_generation_dto(row) -> dict[str, Any]:
    return {
        "generation_id": str(row["generation_id"]),
        "session_id": str(row["session_id"]),
        "parser_revision": str(row["parser_revision"]),
        "ordering_revision": str(row["ordering_revision"]),
        "state": str(row["state"]),
        "source_chain_hash": str(row["source_chain_hash"]),
        "object_count": int(row["object_count"]),
        "event_count": int(row["event_count"]),
        "first_order_key": row["first_order_key"],
        "last_order_key": row["last_order_key"],
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "updated_at": _encode_datetime(row["updated_at"]),
        "superseded_at": _encode_datetime(row["superseded_at"]),
    }


def _render_object_manifest_dto(row) -> dict[str, Any]:
    return {
        "object_id": str(row["object_id"]),
        "generation_id": str(row["generation_id"]),
        "session_id": str(row["session_id"]),
        "source_envelope_id": str(row["source_envelope_id"]),
        "object_hash": str(row["object_hash"]),
        "payload_hash": str(row["payload_hash"]),
        "object_path": str(row["object_path"]),
        "uncompressed_size": int(row["uncompressed_size"]),
        "compressed_size": int(row["compressed_size"]),
        "event_count": int(row["event_count"]),
        "user_messages": int(row["user_messages"]),
        "assistant_messages": int(row["assistant_messages"]),
        "tool_calls": int(row["tool_calls"]),
        "abandoned_events": int(row["abandoned_events"]) if row["abandoned_events"] is not None else None,
        "first_user_message_preview": row["first_user_message_preview"],
        "last_visible_text_preview": row["last_visible_text_preview"],
        "semantic_projection_version": int(row["semantic_projection_version"] or 0),
        "first_order_key": row["first_order_key"],
        "last_order_key": row["last_order_key"],
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "retired_at": _encode_datetime(row["retired_at"]),
        "retirement_revision": str(row["retirement_revision"]) if row["retirement_revision"] is not None else None,
    }


def _media_object_dto(row) -> dict[str, Any]:
    return {
        "media_hash": str(row["media_hash"]),
        "state": str(row["state"]),
        "mime_type": row["mime_type"],
        "byte_size": int(row["byte_size"]) if row["byte_size"] is not None else None,
        "object_path": row["object_path"],
        "thumb_hash": row["thumb_hash"],
        "derived_from": row["derived_from"],
        "width": row["width"],
        "height": row["height"],
        "commit_seq": str(row["commit_seq"]),
        "observed_at": _encode_datetime(row["observed_at"]),
        "verified_at": _encode_datetime(row["verified_at"]),
        "deleted_at": _encode_datetime(row["deleted_at"]),
    }


def _media_ref_dto(row) -> dict[str, Any]:
    return {
        "id": int(row["id"]),
        "session_id": str(row["session_id"]),
        "media_hash": str(row["media_hash"]),
        "envelope_id": row["envelope_id"],
        "ref_key": str(row["ref_key"]),
        "state": str(row["state"]),
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "retired_at": _encode_datetime(row["retired_at"]),
        "deletion_revision": str(row["deletion_revision"]) if row["deletion_revision"] is not None else None,
    }


def _projector_state_dto(row) -> dict[str, Any]:
    return {
        "projector": str(row["projector"]),
        "session_id": str(row["session_id"]),
        "desired_revision": str(row["desired_revision"]),
        "completed_revision": str(row["completed_revision"]),
        "claimed_revision": str(row["claimed_revision"]) if row["claimed_revision"] is not None else None,
        "claim_token": row["claim_token"],
        "worker_id": row["worker_id"],
        "claim_expires_at": _encode_datetime(row["claim_expires_at"]),
        "status": str(row["status"]),
        "failure_count": int(row["failure_count"]),
        "last_error_code": row["last_error_code"],
        "last_error_message": row["last_error_message"],
        "retry_at": _encode_datetime(row["retry_at"]),
        "commit_seq": str(row["commit_seq"]),
        "updated_at": _encode_datetime(row["updated_at"]),
    }


def _raw_object_matches(row, immutable: dict[str, Any]) -> bool:
    for key, value in immutable.items():
        existing = row[key]
        if isinstance(value, datetime):
            if _as_aware_utc(existing) != value:
                return False
        elif existing != value:
            return False
    return True


def _u64_key(value: int) -> str:
    if not 0 <= value < 1 << 64:
        raise ValueError("value exceeds u64")
    return f"{value:020d}"


def _source_epoch_conflict(connection, *, reason: str, **evidence: Any) -> dict[str, Any]:
    """Refuse an epoch admission and say why.

    The transport already carries this: `catalogd/server.py` forwards
    `conflict_details` into the 409's `details`. Nothing ever populated it, so
    every admission refusal reached the shipper as a bare "conflict" and the
    engine could only record the manifest probe that followed. Two envelopes
    blocked on 2026-08-04 were still unexplainable three days later for exactly
    this reason.

    Only identity the caller already owns goes into `evidence` — these rows are
    filtered by the caller's own tenant, machine, provider and source — so this
    reveals nothing about anyone else's epochs.
    """
    details: dict[str, Any] = {"reason": reason}
    details.update({key: value for key, value in evidence.items() if value is not None})
    return {
        "source_epoch_conflict": True,
        "conflict_details": details,
        "commit_seq": str(_current_commit_seq(connection)),
    }


def _opaque_source_ids_for_path(source_path: str) -> tuple[str, ...]:
    """Return storage identities for an absolute provider transcript path.

    The engine ships only its stable ``path-sha256`` identity.  The raw
    ``parentSession`` value remains the evidence on the child, so resolve it
    by applying the same hash rather than inventing an alias storage-v2 never
    sends.
    """

    if not source_path or not os.path.isabs(source_path):
        return ()
    candidates = (source_path, os.path.normpath(source_path))
    identities: list[str] = []
    for candidate in candidates:
        identity = f"path-sha256:{hashlib.sha256(candidate.encode()).hexdigest()}"
        if identity not in identities:
            identities.append(identity)
    return tuple(identities)


def _normalized_parent_source_id(source_path: str) -> str | None:
    """Return the indexed identity used for an absolute parent path."""

    identities = _opaque_source_ids_for_path(source_path)
    return identities[-1] if identities else None


# Heartbeats and appends resolve a session from its raw source identity several
# times per write. The raw side leads, pinned to the index that matches what the
# caller knows (machine, provider, source id); sessions are then checked by
# primary key. Letting the planner choose walked every session of the provider.
_SESSIONS_BY_SOURCE_ID = text(
    """
    SELECT DISTINCT r.session_id
    FROM raw_objects AS r INDEXED BY ix_raw_objects_machine_source
    CROSS JOIN sessions AS s ON s.session_id = r.session_id
    WHERE r.machine_id = :machine_id
      AND r.provider = :provider
      AND r.opaque_source_id = :opaque_source_id
      AND s.owner_id = :owner_id
      AND s.machine_id = :machine_id
      AND s.provider = :provider
      AND s.raw_state != 'retired'
      AND s.render_state != 'retired'
    """
)


def _resolve_session_id_by_source_id(
    connection,
    *,
    provider: str,
    opaque_source_id: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    """Resolve one raw source identity in the owner/machine/provider scope."""

    if owner_id is None or not opaque_source_id:
        return None
    rows = connection.execute(
        _SESSIONS_BY_SOURCE_ID,
        {
            "provider": provider,
            "opaque_source_id": opaque_source_id,
            "owner_id": str(owner_id),
            "machine_id": machine_id,
        },
    ).all()
    return str(rows[0][0]) if len(rows) == 1 else None


# The native-id resolver and its retired filter run on most envelope commits.
# Built once so each call binds values instead of rebuilding and re-keying the
# expression tree (about 8% of commit time).
_RETIRED_SESSIONS_AMONG = select(StorageSession.__table__.c.session_id).where(
    StorageSession.__table__.c.session_id.in_(bindparam("session_ids", expanding=True)),
    # The store's canonical retired test: a render retirement (a relinked
    # legacy twin) keeps its raw_state.
    or_(StorageSession.__table__.c.raw_state == "retired", StorageSession.__table__.c.render_state == "retired"),
)
_SESSIONS_BY_NATIVE_ALIAS = (
    select(LiveSessionThread.__table__.c.session_id)
    .select_from(
        LiveSessionThreadAlias.__table__.join(
            LiveSessionThread.__table__, LiveSessionThread.__table__.c.id == LiveSessionThreadAlias.__table__.c.thread_id
        )
    )
    .where(LiveSessionThreadAlias.__table__.c.provider == bindparam("provider"))
    .where(LiveSessionThreadAlias.__table__.c.alias_kind == "provider_session_id")
    .where(LiveSessionThreadAlias.__table__.c.alias_value == bindparam("provider_session_id"))
    .where(
        or_(
            select(StorageSession.__table__.c.session_id)
            .where(
                StorageSession.__table__.c.session_id == LiveSessionThread.__table__.c.session_id,
                StorageSession.__table__.c.owner_id == bindparam("owner_id"),
                StorageSession.__table__.c.machine_id == bindparam("machine_id"),
            )
            .exists(),
            select(LiveSession.__table__.c.session_id)
            .where(
                LiveSession.__table__.c.session_id == LiveSessionThread.__table__.c.session_id,
                LiveSession.__table__.c.owner_id == bindparam("owner_id"),
                LiveSession.__table__.c.machine_id == bindparam("machine_id"),
            )
            .exists(),
        )
    )
    .distinct()
)
_SESSIONS_BY_NATIVE_ID = select(StorageSession.__table__.c.session_id).where(
    StorageSession.__table__.c.provider_session_id == bindparam("provider_session_id"),
    StorageSession.__table__.c.owner_id == bindparam("owner_id"),
    StorageSession.__table__.c.machine_id == bindparam("machine_id"),
    StorageSession.__table__.c.provider == bindparam("provider"),
)


def _without_retired_sessions(connection, session_ids: set[str]) -> set[str]:
    """Drop retired sessions: a retired session is never a parent.

    A source replacement retires the predecessor session but keeps its row,
    which still carries the same native id and source aliases as its
    successor. Counting it made every parent of a replaced source ambiguous,
    so its subagents never bound and every append of the parent re-resolved
    them inside the catalog writer (~0.9 s holds on david010, 2026-10-08).
    """

    if not session_ids:
        return session_ids
    retired = {str(row[0]) for row in connection.execute(_RETIRED_SESSIONS_AMONG, {"session_ids": sorted(session_ids)}).all()}
    return session_ids - retired


def _resolve_session_id_by_provider_session_id(
    connection,
    *,
    provider: str,
    provider_session_id: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    """Resolve one native id only inside an unambiguous owner/machine scope."""

    if owner_id is None or not provider_session_id:
        return None
    scope = {"provider": provider, "provider_session_id": provider_session_id, "owner_id": str(owner_id), "machine_id": machine_id}
    session_ids = {str(row[0]) for row in connection.execute(_SESSIONS_BY_NATIVE_ALIAS, scope).all()}
    session_ids.update(str(row[0]) for row in connection.execute(_SESSIONS_BY_NATIVE_ID, scope).all())
    storage_table = StorageSession.__table__
    # Storage-v2 sessions do not necessarily have a live thread (and therefore
    # cannot have a LiveSessionThreadAlias). OpenCode preserves the parent's
    # native id in the parent's delegation.spawn fact metadata instead. Resolve
    # that durable source evidence in the same owner/machine/provider scope.
    fact_table = SessionProviderFact.__table__
    # Only OpenCode keeps the parent's native id in delegation.spawn facts. The
    # match is a LIKE over the JSON payload, which no index serves, so other
    # providers must not pay a fact-table scan for evidence they never write.
    fact_rows = (
        []
        if provider.strip().lower() != "opencode"
        else connection.execute(
            select(fact_table.c.session_id)
            .select_from(fact_table.join(storage_table, storage_table.c.session_id == fact_table.c.session_id))
            .where(
                fact_table.c.kind == "delegation.spawn",
                fact_table.c.payload_json.contains(f'"parentSessionId":"{provider_session_id}"', autoescape=True),
                storage_table.c.owner_id == str(owner_id),
                storage_table.c.machine_id == machine_id,
                storage_table.c.provider == provider,
            )
            .distinct()
        ).all()
    )
    session_ids.update(str(row[0]) for row in fact_rows)
    session_ids = _without_retired_sessions(connection, session_ids)
    return next(iter(session_ids)) if len(session_ids) == 1 else None


def _resolve_session_id_by_source_path(
    connection,
    *,
    provider: str,
    source_path: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    """Resolve a path through raw identity or an existing scoped binding.

    Storage-v2 persists ``path-sha256`` in the raw envelope and does not send
    a source-path alias. A live binding signal may nevertheless have written
    one before ingest, so accept either representation but bind only when the
    union has exactly one durable session; ambiguity stays unknown.
    """

    if owner_id is None or not source_path or not os.path.isabs(source_path):
        return None
    path_values = (source_path, os.path.normpath(source_path))
    opaque_ids = _opaque_source_ids_for_path(source_path)
    if not opaque_ids:
        return None
    session_ids: set[str] = set()
    alias_table = LiveSessionThreadAlias.__table__
    thread_table = LiveSessionThread.__table__
    storage_table = StorageSession.__table__
    live_table = LiveSession.__table__
    session_key = thread_table.c.session_id
    scope = or_(
        select(storage_table.c.session_id)
        .where(
            storage_table.c.session_id == session_key,
            storage_table.c.owner_id == str(owner_id),
            storage_table.c.machine_id == machine_id,
        )
        .exists(),
        select(live_table.c.session_id)
        .where(
            live_table.c.session_id == session_key,
            live_table.c.owner_id == str(owner_id),
            live_table.c.machine_id == machine_id,
        )
        .exists(),
    )
    session_ids.update(
        str(row[0])
        for row in connection.execute(
            select(thread_table.c.session_id)
            .select_from(alias_table.join(thread_table, thread_table.c.id == alias_table.c.thread_id))
            .where(alias_table.c.provider == provider)
            .where(alias_table.c.alias_kind == "source_path")
            .where(alias_table.c.alias_value.in_(path_values))
            .where(scope)
            .distinct()
        ).all()
    )
    for opaque_source_id in opaque_ids:
        resolved = _resolve_session_id_by_source_id(
            connection,
            provider=provider,
            opaque_source_id=opaque_source_id,
            owner_id=owner_id,
            machine_id=machine_id,
        )
        if resolved is not None:
            session_ids.add(resolved)
    session_ids = _without_retired_sessions(connection, session_ids)
    return next(iter(session_ids)) if len(session_ids) == 1 else None


def _bind_orphan_subagents_to_parent(
    connection,
    *,
    provider: str,
    session_key: str,
    alias_values: list[str],
    parent_source_id: str | None,
    owner_id: str | None,
    machine_id: str,
    commit_seq: int,
    commit_time,
) -> int:
    """Adopt indexed same-scope children after a unique parent resolution."""

    if owner_id is None:
        return 0
    source_parent = (
        _resolve_session_id_by_source_id(
            connection,
            provider=provider,
            opaque_source_id=parent_source_id,
            owner_id=owner_id,
            machine_id=machine_id,
        )
        if parent_source_id is not None
        else None
    )
    source_match = source_parent == session_key
    if not source_match and not alias_values:
        return 0
    session_table = StorageSession.__table__
    # One select per pointer kind, each pinned to its own selective index. As
    # one OR the planner chose subagent_parent_session_id IS NULL, true for
    # almost every session, and walked them all on every append (17 ms on
    # david010); without fresh statistics it picks ix_sessions_owner_id, which
    # one owner's catalog also walks end to end. INDEXED BY holds either way.
    scope = {"provider": provider, "owner_id": str(owner_id), "machine_id": machine_id, "session_key": session_key}
    orphan_rows = []
    if source_match:
        orphan_rows.extend(connection.execute(_ORPHANS_BY_PARENT_SOURCE, {**scope, "parent_source_id": parent_source_id}).all())
    if alias_values:
        orphan_rows.extend(connection.execute(_ORPHANS_BY_PARENT_NATIVE_ID, {**scope, "alias_values": list(alias_values)}).all())
    if not orphan_rows:
        return 0
    bound = 0
    for child_session_id, parent_pointer, child_source_id in orphan_rows:
        if source_match and child_source_id == parent_source_id:
            should_bind = True
        else:
            parent_pointer = str(parent_pointer or "").strip()
            should_bind = (
                bool(parent_pointer)
                and _resolve_session_id_by_provider_session_id(
                    connection,
                    provider=provider,
                    provider_session_id=parent_pointer,
                    owner_id=owner_id,
                    machine_id=machine_id,
                )
                == session_key
            )
        if not should_bind:
            continue
        bound += int(
            connection.execute(
                update(session_table)
                .where(
                    session_table.c.session_id == str(child_session_id),
                    session_table.c.subagent_parent_session_id.is_(None),
                )
                .values(subagent_parent_session_id=session_key, commit_seq=commit_seq, updated_at=commit_time)
            ).rowcount
            or 0
        )
    return bound


def adopt_orphan_subagents_once(engine) -> int:
    """Once per catalog, bind orphan subagents whose parent now resolves.

    A parent adopts its orphans only while it commits. Subagents that named a
    parent made ambiguous by a retired predecessor session never bound, and a
    parent that has since gone quiet will not commit again to adopt them. This
    pass resolves each orphan's parent pointer with the same rules a commit
    uses and binds the unambiguous ones. It is a data reconciliation gated by
    its own ``catalog_meta`` marker, so the catalog schema contract does not
    move.
    """

    from zerg.catalogd.schema import SUBAGENT_PARENT_GENERATION
    from zerg.catalogd.schema import catalog_meta

    session_table = StorageSession.__table__
    bound = 0
    with engine.begin() as connection:
        marker = connection.execute(
            select(catalog_meta.c.subagent_parent_generation).where(catalog_meta.c.singleton == 1)
        ).scalar_one_or_none()
        if marker == SUBAGENT_PARENT_GENERATION:
            return 0
        orphans = connection.execute(
            select(
                session_table.c.session_id,
                session_table.c.provider,
                session_table.c.owner_id,
                session_table.c.machine_id,
                session_table.c.subagent_parent_provider_session_id,
                session_table.c.subagent_parent_source_id,
            ).where(
                session_table.c.subagent_parent_session_id.is_(None),
                or_(
                    session_table.c.subagent_parent_provider_session_id.is_not(None),
                    session_table.c.subagent_parent_source_id.is_not(None),
                ),
            )
        ).all()
        now = datetime.now(UTC)
        commit_seq = None
        for child_id, provider, owner_id, machine_id, pointer, source_pointer in orphans:
            # The same evidence and order a commit uses: the native pointer
            # first, then the raw source identity.
            parent = (
                _resolve_session_id_by_provider_session_id(
                    connection,
                    provider=str(provider),
                    provider_session_id=str(pointer),
                    owner_id=owner_id,
                    machine_id=str(machine_id),
                )
                if pointer
                else None
            )
            if parent is None and pointer:
                # OMP names its parent by an absolute session-file path.
                parent = _resolve_session_id_by_source_path(
                    connection,
                    provider=str(provider),
                    source_path=str(pointer),
                    owner_id=owner_id,
                    machine_id=str(machine_id),
                )
            if parent is None and source_pointer:
                parent = _resolve_session_id_by_source_id(
                    connection,
                    provider=str(provider),
                    opaque_source_id=str(source_pointer),
                    owner_id=owner_id,
                    machine_id=str(machine_id),
                )
            if parent is None or parent == str(child_id):
                continue
            # A lineage write like any other: one catalog commit for the pass,
            # stamped on every row it binds, so readers see a new version.
            if commit_seq is None:
                commit_seq = _advance_commit_seq(connection, now)
            bound += int(
                connection.execute(
                    update(session_table)
                    .where(
                        session_table.c.session_id == str(child_id),
                        session_table.c.subagent_parent_session_id.is_(None),
                    )
                    .values(subagent_parent_session_id=parent, commit_seq=commit_seq, updated_at=now)
                ).rowcount
                or 0
            )
        connection.execute(
            catalog_meta.update().where(catalog_meta.c.singleton == 1).values(subagent_parent_generation=SUBAGENT_PARENT_GENERATION)
        )
    return bound


def release_human_roots_from_worker_flag_once(engine) -> int:
    """Once per catalog, clear the worker flag a merged worker left on a root.

    A worker inherits its parent's managed session id. Until the engine refused
    that id, a worker transcript (an OMP task file, an Antigravity
    ``invoke_subagent`` child) could ship under its parent's session, and its
    ``is_subagent`` fact then marked the parent a worker and hid it. The rows it
    left are exact: a session a person launched from a shell or the UI, flagged
    a worker, with no parent edge of any kind. A real worker carries at least
    the native pointer to its parent; a person's launch is a root. Visibility is
    recomputed through the one policy, so any other hiding reason still holds.
    """

    from zerg.catalogd.schema import HUMAN_ROOT_WORKER_FLAG_GENERATION
    from zerg.catalogd.schema import catalog_meta
    from zerg.provider_contract.session_visibility_policy import HUMAN_LAUNCH_ACTORS

    session_table = StorageSession.__table__
    catalog = LiveSessionCatalog.__table__
    card = LiveTimelineCard.__table__
    thread = LiveSessionThread.__table__
    projector_table = ProjectorState.__table__
    released = 0
    with engine.begin() as connection:
        marker = connection.execute(
            select(catalog_meta.c.human_root_worker_flag_generation).where(catalog_meta.c.singleton == 1)
        ).scalar_one_or_none()
        if marker == HUMAN_ROOT_WORKER_FLAG_GENERATION:
            return 0
        rows = (
            connection.execute(
                select(session_table).where(
                    session_table.c.is_subagent == 1,
                    session_table.c.launch_actor.in_(sorted(HUMAN_LAUNCH_ACTORS)),
                    session_table.c.subagent_parent_session_id.is_(None),
                    session_table.c.subagent_parent_provider_session_id.is_(None),
                    session_table.c.subagent_parent_source_id.is_(None),
                )
            )
            .mappings()
            .all()
        )
        now = datetime.now(UTC)
        commit_seq = _advance_commit_seq(connection, now) if rows else None
        for row in rows:
            session_id = str(row["session_id"])
            primary_branch_kind = connection.execute(
                select(thread.c.branch_kind).where(thread.c.session_id == session_id, thread.c.is_primary == 1)
            ).scalar_one_or_none()
            hidden = int(
                evaluate_origin_visibility(
                    SessionVisibilityFacts(
                        provider=row["provider"],
                        project=row["project"],
                        environment=row["environment"],
                        origin_kind=row["origin_kind"],
                        launch_actor=row["launch_actor"],
                        launch_surface=row["launch_surface"],
                        cwd=row["cwd"],
                        machine_id=row["machine_id"],
                        primary_thread_is_worker_only=primary_branch_kind == "subagent",
                        is_subagent=False,
                    )
                ).system_hidden
            )
            released += int(
                connection.execute(
                    update(session_table)
                    .where(session_table.c.session_id == session_id, session_table.c.is_subagent == 1)
                    .values(is_subagent=0, hidden_from_default_timeline=hidden, commit_seq=commit_seq, updated_at=now)
                ).rowcount
                or 0
            )
            for policy_table in (catalog, card):
                connection.execute(
                    update(policy_table)
                    .where(policy_table.c.session_id == session_id)
                    .values(hidden_from_default_timeline=hidden, updated_at=now)
                )
            connection.execute(
                update(thread)
                .where(thread.c.session_id == session_id, thread.c.is_primary == 1)
                .values(hidden_from_default_timeline=hidden, updated_at=now)
            )
            # Search carries its own copy of the visibility; re-project it.
            connection.execute(
                update(projector_table)
                .where(projector_table.c.session_id == session_id)
                .values(
                    desired_revision=commit_seq,
                    desired_at=now,
                    claimed_revision=None,
                    claim_token=None,
                    worker_id=None,
                    claim_expires_at=None,
                    status="idle",
                    retry_at=None,
                    commit_seq=commit_seq,
                    updated_at=now,
                )
            )
        connection.execute(
            catalog_meta.update()
            .where(catalog_meta.c.singleton == 1)
            .values(human_root_worker_flag_generation=HUMAN_ROOT_WORKER_FLAG_GENERATION)
        )
    return released


def _active_session_ids(connection, *, limit: int, days_back: int, observed_at: datetime) -> list[str]:
    live = LiveSession.__table__
    catalog = LiveSessionCatalog.__table__
    cutoff = observed_at - timedelta(days=days_back)
    rows = connection.execute(
        select(live.c.session_id)
        .join(catalog, catalog.c.session_id == live.c.session_id)
        .where(
            live.c.state.notin_(("missing", "ended")),
            catalog.c.user_hidden_from_timeline == 0,
            live.c.last_seen_at >= cutoff,
        )
        .order_by(live.c.last_seen_at.desc(), live.c.updated_at.desc(), live.c.session_id.desc())
        .limit(limit)
    ).all()
    return [str(row[0]) for row in rows]


def _runtime_activity_facts(
    connection,
    *,
    events: list[Any],
    updated_runtime_keys: set[str],
) -> list[ReducerFact]:
    """Promote accepted runtime phase events into the served fact reducer.

    Runtime events already update the authoritative ``LiveRuntimeState`` row.
    The served session contract intentionally ignores that row, so failing to
    reduce the same accepted event left short Console turns with zero canonical
    activity heads.  Bind every promoted event to its exact durable run before
    it can become served evidence.
    """

    from zerg.services.session_runtime import phase_freshness_ms

    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    facts: list[ReducerFact] = []
    for event in events:
        if event.runtime_key not in updated_runtime_keys or event.kind != "phase_signal":
            continue
        if event.session_id is None or event.run_id is None:
            continue
        phase = str(event.phase or "").strip().lower()
        freshness_ms = event.freshness_ms if event.freshness_ms is not None else phase_freshness_ms(phase)
        if phase not in {"thinking", "running", "blocked", "stalled", "needs_user", "idle"} or freshness_ms is None:
            continue
        session_id = str(event.session_id)
        run_id = str(event.run_id)
        bound = connection.execute(
            select(run_table.c.id)
            .select_from(run_table.join(thread_table, thread_table.c.id == run_table.c.thread_id))
            .where(run_table.c.id == run_id, thread_table.c.session_id == session_id)
        ).scalar_one_or_none()
        if bound is None:
            continue
        occurred_at = _as_aware_utc(event.occurred_at)
        if occurred_at is None:
            continue
        raw_source = str(event.source or "runtime_event").strip() or "runtime_event"
        value = {
            "authority_class": "provider_runtime",
            "provider": str(event.provider),
            "session_id": session_id,
            "run_id": run_id,
            "kind": phase,
            "raw_kind": phase,
            "tool_name": str(event.tool_name) if event.tool_name else None,
            "source": raw_source,
            "observed_at": occurred_at.isoformat(),
            "valid_until": (occurred_at + timedelta(milliseconds=freshness_ms)).isoformat(),
        }
        dedupe_key = hashlib.sha256(f"runtime-activity:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest()
        facts.append(
            ReducerFact(
                family="activity",
                subject_key=f"run:{run_id}",
                source=raw_source,
                source_epoch=run_id,
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=canonical_evidence_hash(value),
                value=value,
                observed_at=occurred_at,
                session_id=session_id,
                valid_until=occurred_at + timedelta(milliseconds=freshness_ms),
                raw_locator=f"runtime:{raw_source}:{event.dedupe_key}"[:1024],
            )
        )
    return facts


#: How long one observed delegation snapshot may speak for the session. Its own
#: clock on purpose: activity expires in 90-600s, but a background agent
#: outlives turns, and a snapshot that vanished while the work continued is the
#: defect this axis exists to fix. The producer may narrow it per observation.
_DELEGATION_DEFAULT_FRESHNESS_MS = 30 * 60 * 1000
#: How long an unfinished worker with no live signal of its own keeps reading
#: as running after its transcript last moved. Long enough for a slow tool
#: call; short enough that a worker that died mid-step stops claiming work.
_UNFINISHED_SUBAGENT_RUNNING_WINDOW = timedelta(minutes=15)
_DELEGATION_KIND_LIMIT = 8
_DELEGATION_COUNT_LIMIT = 256


#: Families bounded by SHADOW_STATE_FACT_HEAD_LIMIT. delegation_lifecycle is
#: read separately, only for subagents a delegation registry names: it keeps
#: one head per subagent ever started, so a long session outgrows any cap.
_STATE_HEAD_FAMILIES = ("activity", "control", "continuation", "delegation")


def _merge_registry_lifecycle_heads(connection, heads_by_session: dict[str, list[dict[str, Any]]]) -> dict[str, list[dict[str, Any]]]:
    """Append each session's registry-matched lifecycle heads in place."""
    for session_id, lifecycle in read_registry_lifecycle_heads(connection, heads_by_session=heads_by_session).items():
        heads_by_session.setdefault(session_id, []).extend(lifecycle)
    return heads_by_session


def _subagent_native_variants(value: Any) -> set[str]:
    text = str(value or "").strip()
    if not text:
        return set()
    variants = {text}
    if text.startswith("agent-"):
        bare = text[len("agent-") :]
        if bare:
            variants.add(bare)
    else:
        variants.add(f"agent-{text}")
    return variants


_LIVE_ACTIVITY_RUNNING_STATES = frozenset({"thinking", "running", "executing"})
_LIVE_ACTIVITY_WAITING_STATES = frozenset({"waiting", "blocked", "needs_user", "stalled"})
_LIVE_ACTIVITY_ALL_STATES = _LIVE_ACTIVITY_RUNNING_STATES | _LIVE_ACTIVITY_WAITING_STATES | frozenset({"idle"})


def _extract_activity_head_state(value: Mapping[str, Any]) -> tuple[str | None, str | None, str | None]:
    """Return canonical ``(live_status, tool_name, step_label)`` from an activity FactHead payload."""
    raw_state = next(
        (
            cand_norm
            for cand in (value.get("state"), value.get("kind"), value.get("raw_kind"))
            if (cand_norm := str(cand or "").strip().lower()) in _LIVE_ACTIVITY_ALL_STATES
        ),
        "",
    )
    if not raw_state:
        return None, None, None
    if raw_state in _LIVE_ACTIVITY_RUNNING_STATES:
        live_status = "running"
    elif raw_state in _LIVE_ACTIVITY_WAITING_STATES:
        live_status = "waiting"
    else:
        live_status = "idle"
    raw_tool = value.get("tool_name") or value.get("tool")
    tool_name = raw_tool.strip()[:64] if live_status == "running" and isinstance(raw_tool, str) and raw_tool.strip() else None
    raw_step = value.get("summary") or value.get("detail")
    step_label = raw_step.strip()[:255] if live_status != "idle" and isinstance(raw_step, str) and raw_step.strip() else None
    return live_status, tool_name, step_label


def _enrich_subagent_child_stats(
    connection: Connection,
    *,
    child_ids: list[str],
    now: datetime,
) -> dict[str, dict[str, Any]]:
    """Aggregate child subagent metadata, token usage, duration, and live status."""
    if not child_ids:
        return {}
    from zerg.services.session_state_contract import infer_context_window

    stats: dict[str, dict[str, Any]] = {
        str(cid): {
            "metadata": {},
            "has_usage": False,
            "duration_ms_sum": 0,
            "has_duration": False,
        }
        for cid in child_ids
    }
    fact_table = SessionProviderFact.__table__
    fact_rows = (
        connection.execute(
            select(
                fact_table.c.session_id,
                fact_table.c.kind,
                fact_table.c.payload_json,
            )
            .where(
                fact_table.c.session_id.in_(child_ids),
                fact_table.c.kind.in_(("delegation.metadata", "step.usage", "turn.duration")),
            )
            .order_by(fact_table.c.at.asc(), fact_table.c.source_position.asc(), fact_table.c.id.asc())
        )
        .mappings()
        .all()
    )
    for fact in fact_rows:
        entry = stats.get(str(fact["session_id"]))
        if entry is None:
            continue
        payload = _decode_json_object(fact["payload_json"])
        if not isinstance(payload, dict):
            continue
        kind = str(fact["kind"] or "")
        if kind == "delegation.metadata":
            meta = payload.get("metadata") if isinstance(payload.get("metadata"), Mapping) else payload
            if isinstance(meta, Mapping):
                entry["metadata"].update(dict(meta))
                _copy_delegation_item_metadata(entry, meta, fallback=entry["metadata"])
                if isinstance(meta.get("description"), str) and meta["description"].strip():
                    entry["description"] = meta["description"].strip()[:255]
                elif not entry.get("description"):
                    fallback_name = meta.get("agent_nickname") or meta.get("subagent_name")
                    if isinstance(fallback_name, str) and fallback_name.strip():
                        entry["description"] = fallback_name.strip()[:255]
                if isinstance(meta.get("finished"), bool):
                    entry["finished"] = meta["finished"]
                tool_use_id = meta.get("parent_tool_call_id") or meta.get("tool_use_id") or meta.get("toolUseId")
                if isinstance(tool_use_id, str) and tool_use_id.strip():
                    entry.setdefault("parent_tool_call_id", tool_use_id.strip())
        elif kind == "step.usage":
            if type(payload.get("output_tokens")) is not int:
                continue
            entry["has_usage"] = True
            output_tokens = max(0, int(payload["output_tokens"]))
            if type(payload.get("context_tokens")) is int:
                context_tokens = max(0, int(payload["context_tokens"]))
            else:
                context_tokens = sum(
                    max(0, int(payload[key]))
                    for key in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
                    if type(payload.get(key)) is int
                )
            entry["context_tokens"] = context_tokens
            entry["input_tokens"] = context_tokens
            entry["output_tokens"] = output_tokens
            entry["total_tokens"] = context_tokens + output_tokens
            entry["tokens"] = entry["total_tokens"]
            if type(payload.get("context_window")) is int and int(payload["context_window"]) > 0:
                entry["context_window"] = int(payload["context_window"])
            model = payload.get("model")
            if isinstance(model, str) and model.strip() and not entry.get("model"):
                entry["model"] = model.strip()[:128]
        elif kind == "turn.duration":
            dur = payload.get("duration_ms")
            if type(dur) is int and dur >= 0:
                entry["has_duration"] = True
                entry["duration_ms_sum"] += int(dur)

    head_table = FactHead.__table__
    head_rows = (
        connection.execute(
            select(
                head_table.c.session_id,
                head_table.c.family,
                head_table.c.valid_until,
                head_table.c.observed_at,
                head_table.c.value_json,
            )
            .where(
                head_table.c.session_id.in_(child_ids),
                head_table.c.family == "activity",
            )
            .order_by(head_table.c.updated_commit_seq.asc())
        )
        .mappings()
        .all()
    )
    for head in head_rows:
        sid = str(head["session_id"] or "")
        entry = stats.get(sid)
        if entry is None:
            continue
        valid_until = _as_aware_utc(head["valid_until"]) if head["valid_until"] is not None else None
        if valid_until is not None and valid_until <= now:
            continue
        value = _decode_json_object(head["value_json"])
        if not isinstance(value, dict):
            continue
        live_status, tool_name, step_label = _extract_activity_head_state(value)
        if live_status is not None:
            entry["live_status"] = live_status
            if head["observed_at"] is not None:
                entry["live_observed_at"] = _encode_datetime(head["observed_at"])
            if valid_until is not None:
                entry["live_valid_until"] = _encode_datetime(valid_until)
            if tool_name is not None:
                entry["live_current_tool"] = tool_name
            else:
                entry.pop("live_current_tool", None)
            if step_label is not None:
                entry["live_step_label"] = step_label
            else:
                entry.pop("live_step_label", None)

    # A worker with no live runtime signal of its own (an Antigravity worker
    # runs inside its parent's process) still says in its transcript whether
    # it has finished. Unfinished is running only while its transcript is
    # still moving: `finished` has no clock of its own, so a worker that died
    # mid-step would otherwise read as running forever.
    unfinished = [sid for sid, entry in stats.items() if "live_status" not in entry and entry.get("finished") is False]
    if unfinished:
        storage = StorageSession.__table__
        horizon = now - _UNFINISHED_SUBAGENT_RUNNING_WINDOW
        for sid, last_activity_at in connection.execute(
            select(storage.c.session_id, storage.c.last_activity_at).where(storage.c.session_id.in_(unfinished))
        ).all():
            last_activity = _as_aware_utc(last_activity_at) if last_activity_at is not None else None
            if last_activity is not None and last_activity > horizon:
                stats[str(sid)]["live_status"] = "running"
                stats[str(sid)]["live_observed_at"] = _encode_datetime(last_activity)
                stats[str(sid)]["live_valid_until"] = _encode_datetime(last_activity + _UNFINISHED_SUBAGENT_RUNNING_WINDOW)

    out: dict[str, dict[str, Any]] = {}
    for sid, entry in stats.items():
        context_tokens = entry.get("context_tokens")
        model = entry.get("model")
        context_window = entry.get("context_window")
        if context_window is None and (model or isinstance(context_tokens, int)):
            context_window = infer_context_window(None, model, context_tokens)
        out[sid] = {
            "metadata": entry["metadata"],
            "agent_type": entry.get("agent_type"),
            "description": entry.get("description"),
            "model": model,
            "is_fork": entry.get("is_fork"),
            "parent_agent_id": entry.get("parent_agent_id"),
            "spawn_depth": entry.get("spawn_depth"),
            "finished": entry.get("finished"),
            "live_status": entry.get("live_status"),
            "live_observed_at": entry.get("live_observed_at"),
            "live_valid_until": entry.get("live_valid_until"),
            "live_current_tool": entry.get("live_current_tool"),
            "live_step_label": entry.get("live_step_label"),
            "duration_ms": entry["duration_ms_sum"] if entry["has_duration"] else None,
            "input_tokens": entry.get("input_tokens") if entry["has_usage"] else None,
            "output_tokens": entry.get("output_tokens") if entry["has_usage"] else None,
            "total_tokens": entry.get("total_tokens") if entry["has_usage"] else None,
            "tokens": entry.get("tokens") if entry["has_usage"] else None,
            "context_tokens": context_tokens if entry["has_usage"] else None,
            "context_window": context_window,
        }
    return out


def _attach_delegation_children(connection, *, facts: list[dict[str, Any]], heads_by_session: Mapping[str, Any]) -> None:
    """Join named tasks to source-authored child lineage within this read snapshot."""
    requested: dict[str, set[str]] = {}
    native_requested: dict[tuple[str, str], str] = {}
    native_id_requested: dict[str, set[str]] = {}
    fallback_parent_ids: set[str] = set()
    by_session = {str(fact["catalog"]["session_id"]): fact for fact in facts}
    for session_id, fact in by_session.items():
        latest_run = fact.get("latest_run") or {}
        run_id = latest_run.get("id")
        catalog = fact.get("catalog") or {}
        readiness = fact.get("readiness") or {}
        is_console = (
            str(latest_run.get("launch_origin") or "") == "console_turn"
            or catalog.get("origin_kind") == "console"
            or readiness.get("execution_lifetime") == "one_shot"
            or catalog.get("launch_surface") in {"web", "ios", "api"}
        )
        session_heads = heads_by_session.get(session_id, [])
        has_delegation_head = any(head["family"] == "delegation" for head in session_heads)
        if catalog.get("ended_at") is None and not has_delegation_head:
            fallback_parent_ids.add(session_id)
        if not run_id:
            continue
        # Console processes outlive individual runs between background-task wakes;
        # delegation still binds to the latest run during those gaps.
        if latest_run.get("ended_at") is not None and not is_console:
            continue
        for head in session_heads:
            if head["family"] not in {"delegation", "delegation_lifecycle"}:
                continue
            value = json.loads(head["value_json"])
            if value.get("run_id") != str(run_id):
                continue
            items = (
                [*(value.get("items") or []), *(value.get("recent_items") or [])] if head["family"] == "delegation" else [value.get("item")]
            )
            for item in items or []:
                if not isinstance(item, Mapping):
                    continue
                tool_id = item.get("parent_tool_call_id")
                if item.get("kind") in {"subagent", "agent", "teammate", "workflow", "other"} and isinstance(tool_id, str) and tool_id:
                    requested.setdefault(session_id, set()).add(tool_id)
                native_id = item.get("native_child_id")
                native_path = item.get("native_child_source_path")
                if (
                    item.get("kind") in {"subagent", "agent", "teammate", "workflow"}
                    and isinstance(native_id, str)
                    and native_id
                    and isinstance(native_path, str)
                ):
                    for opaque_id in _opaque_source_ids_for_path(native_path):
                        native_requested[(session_id, opaque_id)] = f"native:{native_id}"
                elif item.get("kind") in {"subagent", "agent", "teammate", "workflow", "other"}:
                    for candidate_key in (native_id, item.get("id")):
                        if isinstance(candidate_key, str) and candidate_key.strip():
                            native_id_requested.setdefault(session_id, set()).add(candidate_key.strip())
    _attach_native_delegation_children(connection, by_session=by_session, requested=native_requested)
    parent_ids_to_walk = list(set(requested) | set(native_id_requested) | fallback_parent_ids)
    fallback_candidates_by_root: dict[str, list[dict[str, Any]]] = {}
    if parent_ids_to_walk:
        child = StorageSession.__table__
        parent = child.alias("delegation_parent")
        rendered = (child.c.render_state == "ready") & child.c.current_render_generation.is_not(None)
        parent_scope_rows = (
            connection.execute(
                select(
                    parent.c.session_id,
                    parent.c.owner_id,
                    parent.c.provider,
                    parent.c.machine_id,
                ).where(parent.c.session_id.in_(parent_ids_to_walk))
            )
            .mappings()
            .all()
        )
        parent_scope = {str(r["session_id"]): r for r in parent_scope_rows}
        descendants_by_root: dict[str, list[tuple[int, Mapping[str, Any]]]] = {sid: [] for sid in parent_scope}
        frontier_to_root: dict[str, str] = {sid: sid for sid in parent_scope}
        visited_sessions: set[str] = set(parent_scope)
        explicit_roots = set(requested) | set(native_id_requested)
        for depth_index in range(6):
            if not frontier_to_root:
                break
            frontier_ids = list(frontier_to_root)
            fallback_only_frontier = all(frontier_to_root[fid] not in explicit_roots for fid in frontier_ids)
            where_clauses = [
                child.c.subagent_parent_session_id.in_(frontier_ids),
                child.c.raw_state != "retired",
                child.c.render_state != "retired",
                child.c.is_subagent == 1,
            ]
            # For sessions without a delegation head (fallback scan only), skip
            # already-ended historical children in SQL so busy parents never pull
            # hundreds of closed subagents on every read.
            if fallback_only_frontier:
                where_clauses.append(child.c.ended_at.is_(None))
            rows = (
                connection.execute(
                    select(
                        child.c.subagent_parent_session_id,
                        child.c.subagent_parent_tool_call_id,
                        child.c.session_id,
                        child.c.owner_id,
                        child.c.provider,
                        child.c.machine_id,
                        child.c.provider_session_id,
                        child.c.summary_title,
                        child.c.started_at,
                        child.c.last_activity_at,
                        child.c.ended_at,
                        case((rendered, child.c.user_messages), else_=None).label("user_messages"),
                        case((rendered, child.c.assistant_messages), else_=None).label("assistant_messages"),
                        case((rendered, child.c.tool_calls), else_=None).label("tool_calls"),
                    ).where(*where_clauses)
                )
                .mappings()
                .all()
            )
            next_frontier: dict[str, str] = {}
            for row in rows:
                cid = str(row["session_id"])
                if cid in visited_sessions:
                    continue
                direct_parent = str(row["subagent_parent_session_id"])
                root_id = frontier_to_root.get(direct_parent)
                if root_id is None:
                    continue
                scope = parent_scope.get(root_id)
                if scope is None:
                    continue
                if (
                    str(row["owner_id"]) != str(scope["owner_id"])
                    or str(row["provider"]) != str(scope["provider"])
                    or str(row["machine_id"]) != str(scope["machine_id"])
                ):
                    continue
                visited_sessions.add(cid)
                descendants_by_root[root_id].append((depth_index + 1, row))
                next_frontier[cid] = root_id
            frontier_to_root = next_frontier

        all_child_ids = [str(row["session_id"]) for rows_list in descendants_by_root.values() for _, row in rows_list]
        aliases_by_child: dict[str, set[str]] = {}
        if all_child_ids and native_id_requested:
            alias = LiveSessionThreadAlias.__table__
            thread = LiveSessionThread.__table__
            for arow in connection.execute(
                select(thread.c.session_id, alias.c.alias_value)
                .select_from(alias.join(thread, thread.c.id == alias.c.thread_id))
                .where(
                    thread.c.session_id.in_(all_child_ids),
                    alias.c.alias_kind == "provider_session_id",
                )
            ).mappings():
                aliases_by_child.setdefault(str(arow["session_id"]), set()).update(_subagent_native_variants(arow["alias_value"]))

        ambiguous: set[tuple[str, str]] = set()
        for root_id, rows_list in descendants_by_root.items():
            req_tools = requested.get(root_id, set())
            req_native = native_id_requested.get(root_id, set())
            is_fallback_root = root_id in fallback_parent_ids
            children = by_session[root_id].setdefault("delegation_children", {}) if (req_tools or req_native) else None
            for spawn_depth, row in rows_list:
                cid = str(row["session_id"])
                child_payload = {
                    "session_id": cid,
                    "summary_title": str(row["summary_title"]).strip() if row["summary_title"] else None,
                    "started_at": _encode_datetime(row["started_at"]),
                    "last_activity_at": _encode_datetime(row["last_activity_at"]),
                    "ended_at": _encode_datetime(row["ended_at"]),
                    "user_messages": int(row["user_messages"]) if row["user_messages"] is not None else None,
                    "assistant_messages": int(row["assistant_messages"]) if row["assistant_messages"] is not None else None,
                    "tool_calls": int(row["tool_calls"]) if row["tool_calls"] is not None else None,
                }
                if is_fallback_root and row["ended_at"] is None:
                    fallback_entry = dict(child_payload)
                    direct_parent = str(row["subagent_parent_session_id"] or "")
                    if direct_parent and direct_parent != root_id:
                        fallback_entry["parent_agent_id"] = direct_parent
                    fallback_entry["spawn_depth"] = spawn_depth
                    fallback_candidates_by_root.setdefault(root_id, []).append(fallback_entry)
                if children is None:
                    continue
                tool_id = str(row["subagent_parent_tool_call_id"] or "").strip()
                if tool_id and tool_id in req_tools:
                    coordinate = (root_id, tool_id)
                    if tool_id in children or coordinate in ambiguous:
                        children.pop(tool_id, None)
                        ambiguous.add(coordinate)
                    else:
                        children[tool_id] = dict(child_payload)
                if req_native:
                    child_variants = _subagent_native_variants(row["provider_session_id"]) | aliases_by_child.get(cid, set())
                    for match_key in child_variants & req_native:
                        native_key = f"native:{match_key}"
                        coordinate = (root_id, native_key)
                        if coordinate in ambiguous:
                            continue
                        existing = children.get(native_key)
                        if existing is not None:
                            if existing["session_id"] != cid:
                                children.pop(native_key, None)
                                ambiguous.add(coordinate)
                            continue
                        children[native_key] = dict(child_payload)

    enrich_ids: list[str] = []
    seen_enrich: set[str] = set()
    for fact in facts:
        for entry in (fact.get("delegation_children") or {}).values():
            cid = str(entry.get("session_id") or "")
            if cid and cid not in seen_enrich:
                seen_enrich.add(cid)
                enrich_ids.append(cid)
    for entries in fallback_candidates_by_root.values():
        for entry in entries:
            cid = str(entry.get("session_id") or "")
            if cid and cid not in seen_enrich:
                seen_enrich.add(cid)
                enrich_ids.append(cid)
    if enrich_ids:
        now = datetime.now(UTC)
        enriched_map = _enrich_subagent_child_stats(connection, child_ids=enrich_ids, now=now)
        enrichment_keys = (
            "agent_type",
            "description",
            "model",
            "is_fork",
            "parent_agent_id",
            "spawn_depth",
            "finished",
            "live_status",
            "live_observed_at",
            "live_valid_until",
            "live_current_tool",
            "live_step_label",
            "tokens",
            "context_tokens",
            "context_window",
            "duration_ms",
        )
        for fact in facts:
            for entry in (fact.get("delegation_children") or {}).values():
                cid = str(entry.get("session_id") or "")
                extra = enriched_map.get(cid)
                if not extra:
                    continue
                for key in enrichment_keys:
                    if extra.get(key) is not None:
                        entry[key] = extra[key]
                if entry.get("duration_ms") is None:
                    started_dt = _parse_iso_utc(entry.get("started_at"))
                    ended_dt = _parse_iso_utc(entry.get("ended_at"))
                    if started_dt is not None and ended_dt is not None:
                        delta_ms = int(round((ended_dt - started_dt).total_seconds() * 1000))
                        if delta_ms >= 0:
                            entry["duration_ms"] = delta_ms
        for root_id, entries in fallback_candidates_by_root.items():
            active_children: list[dict[str, Any]] = []
            for entry in entries:
                cid = str(entry.get("session_id") or "")
                extra = enriched_map.get(cid)
                if not extra:
                    continue
                if extra.get("finished") is True:
                    continue
                if extra.get("live_status") not in {"running", "waiting"}:
                    continue
                for key in enrichment_keys:
                    if extra.get(key) is not None:
                        if key in {"parent_agent_id", "spawn_depth"} and entry.get(key) is not None:
                            continue
                        entry[key] = extra[key]
                active_children.append(entry)
            if active_children:
                by_session[root_id]["active_child_sessions"] = active_children


def _attach_native_delegation_children(connection, *, by_session: Mapping[str, Any], requested: Mapping[tuple[str, str], str]) -> None:
    """Resolve exact OMP task artifacts, never reusable job handles."""
    if not requested:
        return
    child = StorageSession.__table__
    parent = child.alias("native_delegation_parent")
    raw = LiveRawObject.__table__
    rendered = (child.c.render_state == "ready") & child.c.current_render_generation.is_not(None)
    rows = connection.execute(
        select(
            child.c.subagent_parent_session_id,
            raw.c.opaque_source_id,
            child.c.session_id,
            child.c.started_at,
            child.c.last_activity_at,
            case((rendered, child.c.user_messages), else_=None).label("user_messages"),
            case((rendered, child.c.assistant_messages), else_=None).label("assistant_messages"),
            case((rendered, child.c.tool_calls), else_=None).label("tool_calls"),
        )
        .select_from(
            child.join(parent, parent.c.session_id == child.c.subagent_parent_session_id).join(raw, raw.c.session_id == child.c.session_id)
        )
        .where(
            child.c.subagent_parent_session_id.in_({key[0] for key in requested}),
            raw.c.opaque_source_id.in_({key[1] for key in requested}),
            child.c.owner_id == parent.c.owner_id,
            child.c.provider == parent.c.provider,
            child.c.provider == "omp",
            raw.c.provider == "omp",
            child.c.machine_id == parent.c.machine_id,
            child.c.is_subagent == 1,
            child.c.raw_state != "retired",
            child.c.render_state != "retired",
        )
        .distinct()
    ).mappings()
    ambiguous: set[tuple[str, str]] = set()
    for row in rows:
        session_id = str(row["subagent_parent_session_id"])
        key = requested.get((session_id, str(row["opaque_source_id"])))
        if key is None:
            continue
        children = by_session[session_id].setdefault("delegation_children", {})
        coordinate = (session_id, key)
        if coordinate in ambiguous:
            continue
        existing = children.get(key)
        if existing is not None:
            if existing["session_id"] != str(row["session_id"]):
                children.pop(key)
                ambiguous.add(coordinate)
            continue
        children[key] = {
            "session_id": str(row["session_id"]),
            "started_at": _encode_datetime(row["started_at"]),
            "last_activity_at": _encode_datetime(row["last_activity_at"]),
            "user_messages": int(row["user_messages"]) if row["user_messages"] is not None else None,
            "assistant_messages": int(row["assistant_messages"]) if row["assistant_messages"] is not None else None,
            "tool_calls": int(row["tool_calls"]) if row["tool_calls"] is not None else None,
        }


def _parse_iso_utc(value: Any) -> datetime | None:
    if isinstance(value, datetime):
        return _as_aware_utc(value)
    if not isinstance(value, str) or not value.strip():
        return None
    try:
        return _as_aware_utc(datetime.fromisoformat(value.strip().replace("Z", "+00:00")))
    except ValueError:
        return None


def _copy_delegation_item_metadata(
    target: dict[str, Any],
    raw: Mapping[str, Any],
    fallback: Mapping[str, Any] | None = None,
) -> None:
    """Validate and copy optional subagent lineage/model fields."""

    def _pick(key: str) -> Any:
        val = raw.get(key)
        if val is None and isinstance(fallback, Mapping):
            return fallback.get(key)
        return val

    agent_type = _pick("agent_type") or _pick("agent_role") or _pick("subagent_type")
    if isinstance(agent_type, str) and agent_type.strip():
        target["agent_type"] = agent_type.strip()[:64]
    else:
        target.pop("agent_type", None)

    model = _pick("model")
    if isinstance(model, str) and model.strip():
        target["model"] = model.strip()[:128]
    else:
        target.pop("model", None)

    is_fork = _pick("is_fork")
    if isinstance(is_fork, bool):
        target["is_fork"] = is_fork
    else:
        target.pop("is_fork", None)

    parent_agent_id = _pick("parent_agent_id")
    if isinstance(parent_agent_id, str) and 0 < len(parent_agent_id.strip()) <= 256:
        target["parent_agent_id"] = parent_agent_id.strip()
    else:
        target.pop("parent_agent_id", None)

    spawn_depth = _pick("spawn_depth")
    if spawn_depth is None:
        spawn_depth = _pick("depth")
    if type(spawn_depth) is int and 0 <= spawn_depth <= 32:
        target["spawn_depth"] = spawn_depth
    else:
        target.pop("spawn_depth", None)


# Keep catalogd's import graph free of zerg.services / zerg.database; parity with
# session_state_contract.TERMINAL_DELEGATION_STATUSES is verified in tests.
TERMINAL_DELEGATION_STATUSES = frozenset(
    {"completed", "failed", "killed", "stopped", "cancelled", "canceled", "aborted", "timed_out", "expired", "done", "error"}
)


def _is_interim_task_notification(item: Mapping[str, Any]) -> bool:
    """True when a task notification is an interim pause rather than a terminal exit.

    Provider parser arms set ``interim=True`` structurally. The fallback check
    handles pre-existing Claude facts stored before the parser emitted the flag.
    """
    if item.get("interim") is True:
        return True
    summary = item.get("summary")
    if isinstance(summary, str) and summary.strip().lower().endswith("is waiting on its own background work"):
        return True
    note = item.get("note")
    if isinstance(note, str):
        lower = note.lower()
        if "stopped with background work of its own still running" in lower or "result below may be interim" in lower:
            return True
    return False


def _normalize_task_notification_terminal_status(raw_status: Any) -> str | None:
    """Return normalized terminal status or None for intermediate streaming notifications."""
    if not isinstance(raw_status, str):
        return None
    cleaned = raw_status.strip().lower()
    if cleaned not in TERMINAL_DELEGATION_STATUSES:
        return None
    if cleaned == "completed":
        return "completed"
    if cleaned in {"failed", "timed_out"}:
        return "failed"
    return "cancelled"


def _extract_terminal_task_notifications(
    provider_facts: Sequence[Mapping[str, Any]],
    *,
    default_at: datetime,
) -> list[tuple[str | None, str | None, str, str | None, datetime]]:
    entries: list[tuple[str | None, str | None, str, str | None, datetime]] = []
    for fact in provider_facts:
        if fact.get("kind") != "delegation.task_notification":
            continue
        payload = _delegation_payload(fact)
        if not isinstance(payload, Mapping):
            continue
        fact_at = _parse_iso_utc(fact.get("at")) or default_at
        candidates: list[Mapping[str, Any]] = [payload]
        additional = payload.get("additional_items")
        if isinstance(additional, list):
            candidates.extend(item for item in additional if isinstance(item, Mapping))
        for item in candidates:
            if _is_interim_task_notification(item):
                continue
            norm_status = _normalize_task_notification_terminal_status(item.get("status"))
            if norm_status is None:
                continue
            raw_task_id = item.get("task_id")
            task_id = raw_task_id.strip() if isinstance(raw_task_id, str) and raw_task_id.strip() else None
            raw_tool_use_id = item.get("tool_use_id")
            tool_use_id = raw_tool_use_id.strip() if isinstance(raw_tool_use_id, str) and raw_tool_use_id.strip() else None
            if not task_id and not tool_use_id:
                continue
            raw_summary = item.get("summary")
            summary = raw_summary.strip()[:512] if isinstance(raw_summary, str) and raw_summary.strip() else None
            entries.append((task_id, tool_use_id, norm_status, summary, fact_at))
    return entries


def _item_live_anchor(item: Mapping[str, Any]) -> datetime | None:
    """Newest timestamp at which this delegation item was observed live."""
    candidates: list[datetime] = []
    for key in ("last_live_observed_at", "registered_at", "first_observed_at"):
        parsed = _parse_iso_utc(item.get(key))
        if parsed is not None:
            candidates.append(parsed)
    progress = item.get("native_progress")
    if isinstance(progress, Mapping):
        progress_at = _parse_iso_utc(progress.get("observed_at"))
        if progress_at is not None:
            candidates.append(progress_at)
    return max(candidates) if candidates else None


def _delegation_active_summary(items: Sequence[Mapping[str, Any]]) -> tuple[int, dict[str, int]]:
    """Count non-internal, non-terminal active items and break down by kind."""
    count = 0
    kinds: dict[str, int] = {}
    for item in items:
        if item.get("internal") is True:
            continue
        status = str(item.get("status") or "").strip().lower()
        if status in TERMINAL_DELEGATION_STATUSES:
            continue
        count += 1
        kind = str(item.get("kind") or "")
        if kind:
            kinds[kind] = kinds.get(kind, 0) + 1
    return count, kinds


_DELEGATION_TERMINAL_CLOCK_SKEW = timedelta(seconds=5)


def _lookup_terminal_task_notification(
    item: Mapping[str, Any],
    *,
    by_task_id: Mapping[str, tuple[datetime, str, str | None]],
    by_tool_use_id: Mapping[str, tuple[datetime, str, str | None]],
) -> tuple[datetime, str, str | None] | None:
    hit: tuple[datetime, str, str | None] | None = None
    item_id = item.get("id")
    if isinstance(item_id, str) and item_id in by_task_id:
        hit = by_task_id[item_id]
    tool_call_id = item.get("parent_tool_call_id")
    if hit is None and isinstance(tool_call_id, str) and tool_call_id in by_tool_use_id:
        hit = by_tool_use_id[tool_call_id]
    if hit is None:
        return None
    notif_at = hit[0]
    # A transcript notification older than the item's latest live observation
    # cannot retire a currently running or resumed task.
    anchor = _item_live_anchor(item)
    if anchor is not None and notif_at < anchor - _DELEGATION_TERMINAL_CLOCK_SKEW:
        return None
    return hit


def _terminal_delegation_record(
    item: Mapping[str, Any],
    *,
    status: str,
    ended_at: datetime,
    fallback_description: str | None = None,
) -> dict[str, Any]:
    raw_desc = item.get("description")
    description = (
        raw_desc[:512] if isinstance(raw_desc, str) and raw_desc.strip() else (fallback_description[:512] if fallback_description else None)
    )
    record: dict[str, Any] = {
        "id": item["id"],
        "kind": item["kind"],
        "status": status,
        "description": description,
        "first_observed_at": item.get("first_observed_at") or ended_at.isoformat(),
        "ended_at": ended_at.isoformat(),
    }
    _copy_delegation_item_metadata(record, item)
    for key, bound in (
        ("parent_tool_call_id", 256),
        ("native_child_id", 256),
        ("native_child_source_path", 2048),
        ("registered_at", 128),
    ):
        value = item.get(key)
        if isinstance(value, str) and 0 < len(value) <= bound:
            record[key] = value
    if isinstance(item.get("native_progress"), Mapping):
        record["native_progress"] = dict(item["native_progress"])
    return record


def _merge_recent_delegation_items(*groups: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]] | None:
    merged: list[dict[str, Any]] = []
    seen_ids: set[str] = set()
    # Keep newest occurrence when the same id appears in multiple groups.
    for group in reversed(groups):
        for raw in reversed(group):
            if not isinstance(raw, Mapping):
                continue
            item_id = raw.get("id")
            if not isinstance(item_id, str) or not item_id or item_id in seen_ids:
                continue
            seen_ids.add(item_id)
            merged.append(dict(raw))
    merged.reverse()
    if not merged:
        return None
    return merged[-_DELEGATION_COUNT_LIMIT:]


def _recent_terminal_task_notifications(
    connection: Connection,
    *,
    session_id: str,
    since: datetime,
    limit: int = 64,
) -> tuple[dict[str, tuple[datetime, str, str | None]], dict[str, tuple[datetime, str, str | None]]]:
    """Load non-interim terminal task-notifications at or after ``since`` for out-of-order snapshots."""
    fact_table = SessionProviderFact.__table__
    rows = (
        connection.execute(
            select(
                fact_table.c.kind,
                fact_table.c.at,
                fact_table.c.payload_json,
            )
            .where(
                fact_table.c.session_id == session_id,
                fact_table.c.kind == "delegation.task_notification",
                fact_table.c.at >= since.astimezone(UTC).replace(tzinfo=None),
            )
            .order_by(fact_table.c.at.desc(), fact_table.c.id.desc())
            .limit(limit)
        )
        .mappings()
        .all()
    )
    if not rows:
        return {}, {}
    raw_facts: list[dict[str, Any]] = []
    for row in rows:
        payload = _decode_json_object(row["payload_json"])
        if isinstance(payload, dict):
            raw_facts.append({"kind": "delegation.task_notification", "at": row["at"], "payload": payload})
    entries = _extract_terminal_task_notifications(raw_facts, default_at=since)
    by_task_id: dict[str, tuple[datetime, str, str | None]] = {}
    by_tool_use_id: dict[str, tuple[datetime, str, str | None]] = {}
    for task_id, tool_use_id, status, summary, fact_at in entries:
        if task_id and (task_id not in by_task_id or fact_at > by_task_id[task_id][0]):
            by_task_id[task_id] = (fact_at, status, summary)
        if tool_use_id and (tool_use_id not in by_tool_use_id or fact_at > by_tool_use_id[tool_use_id][0]):
            by_tool_use_id[tool_use_id] = (fact_at, status, summary)
    return by_task_id, by_tool_use_id


def _reconcile_delegation_from_task_notifications(
    connection: Connection,
    *,
    session_id: str,
    provider_facts: Sequence[Mapping[str, Any]],
    commit_seq: int | None,
    now: datetime,
) -> int:
    """Retire active delegation items whose transcript carries a terminal task-notification."""
    entries = _extract_terminal_task_notifications(provider_facts, default_at=now)
    if not entries:
        return 0
    by_task_id: dict[str, tuple[datetime, str, str | None]] = {}
    by_tool_use_id: dict[str, tuple[datetime, str, str | None]] = {}
    for task_id, tool_use_id, status, summary, fact_at in entries:
        if task_id and (task_id not in by_task_id or fact_at > by_task_id[task_id][0]):
            by_task_id[task_id] = (fact_at, status, summary)
        if tool_use_id and (tool_use_id not in by_tool_use_id or fact_at > by_tool_use_id[tool_use_id][0]):
            by_tool_use_id[tool_use_id] = (fact_at, status, summary)

    head_table = FactHead.__table__
    head_rows = (
        connection.execute(
            select(head_table).where(
                head_table.c.session_id == session_id,
                head_table.c.family == "delegation",
            )
        )
        .mappings()
        .all()
    )
    if not head_rows:
        return 0

    reducer_facts: list[ReducerFact] = []
    for row in head_rows:
        try:
            prior = json.loads(row["value_json"])
        except (TypeError, ValueError, json.JSONDecodeError):
            continue
        if not isinstance(prior, dict) or not isinstance(prior.get("items"), list) or not prior["items"]:
            continue
        remaining_items: list[dict[str, Any]] = []
        retired_records: list[dict[str, Any]] = []
        matched_ats: list[datetime] = []
        for raw in prior["items"]:
            if not isinstance(raw, Mapping):
                continue
            hit = _lookup_terminal_task_notification(raw, by_task_id=by_task_id, by_tool_use_id=by_tool_use_id)
            if hit is None:
                remaining_items.append(dict(raw))
                continue
            notif_at, norm_status, summary = hit
            matched_ats.append(notif_at)
            retired_records.append(
                _terminal_delegation_record(
                    raw,
                    status=norm_status,
                    ended_at=notif_at,
                    fallback_description=summary,
                )
            )
        if not retired_records:
            continue

        prior_observed = _parse_iso_utc(prior.get("observed_at")) or _parse_iso_utc(row["observed_at"]) or now
        next_observed = max([prior_observed, *matched_ats])
        if next_observed <= prior_observed:
            next_observed = prior_observed + timedelta(microseconds=1)
        prior_valid_until = _parse_iso_utc(prior.get("valid_until")) or _parse_iso_utc(row["valid_until"])
        fresh_valid_until = next_observed + timedelta(milliseconds=_DELEGATION_DEFAULT_FRESHNESS_MS)
        next_valid_until = max(prior_valid_until, fresh_valid_until) if prior_valid_until is not None else fresh_valid_until

        active_count, kinds = _delegation_active_summary(remaining_items)
        prior_recent = [dict(it) for it in (prior.get("recent_items") or []) if isinstance(it, Mapping)]
        recent_items = _merge_recent_delegation_items(prior_recent, retired_records)

        next_value = {
            **prior,
            "count": active_count,
            "kinds": kinds,
            "items": remaining_items,
            "recent_items": recent_items,
            "observed_at": next_observed.isoformat(),
            "valid_until": next_valid_until.isoformat(),
        }
        if len(canonical_value_json(next_value).encode()) > MAX_DELEGATION_VALUE_JSON_BYTES:
            continue
        evidence_hash = canonical_evidence_hash(next_value)
        dedupe_key = hashlib.sha256(f"task-notif:{session_id}:{row['subject_key']}:{row['source']}:{evidence_hash}".encode()).hexdigest()
        reducer_facts.append(
            ReducerFact(
                family="delegation",
                subject_key=str(row["subject_key"]),
                source=str(row["source"]),
                source_epoch=str(row["source_epoch"]),
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=evidence_hash,
                value=next_value,
                observed_at=next_observed,
                session_id=session_id,
                valid_until=next_valid_until,
                raw_locator=f"provider_fact:delegation.task_notification:{session_id}"[:1024],
            )
        )
    if not reducer_facts:
        return 0
    reduced = reduce_fact_batch_setwise(
        connection,
        reducer_facts,
        received_at=now,
        commit_seq_override=commit_seq,
    )
    return reduced.changed_heads


def _runtime_delegation_facts(connection, *, events: list[Any]) -> list[ReducerFact]:
    """Reduce registry observations independently of the parent's activity clock."""
    from zerg.services.session_state_contract import SessionDelegationProgress
    from zerg.services.session_state_contract import SessionDelegationTaskResponse

    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    head_table = FactHead.__table__
    facts: list[ReducerFact] = []
    prior_by_run: dict[tuple[str, str], dict[str, Any]] = {}
    removed_lifecycle_agents: dict[tuple[str, str, str], datetime | None] = {}
    lifecycle_by_agent: dict[tuple[str, str, str], dict[str, Any]] = {}

    def _normalize_delegation_item(
        raw: Mapping[str, Any],
        *,
        occurred_at: datetime,
        previous_items: Mapping[str, Mapping[str, Any]],
        allowed_kinds: frozenset[str] | None = None,
    ) -> dict[str, Any] | None:
        task_id, kind, task_status = raw.get("id"), raw.get("kind"), raw.get("status")
        if (
            not isinstance(task_id, str)
            or not task_id.strip()
            or len(task_id) > 256
            or not isinstance(kind, str)
            or not kind.strip()
            or len(kind) > 32
            or not isinstance(task_status, str)
            or not task_status.strip()
            or len(task_status) > 32
        ):
            return None
        if allowed_kinds is not None and kind not in allowed_kinds:
            return None
        previous_item = previous_items.get(task_id, {})
        registered_at = raw.get("registered_at")
        if registered_at != previous_item.get("registered_at") and registered_at is not None:
            previous_item = {}
        prev_live_at = _parse_iso_utc(previous_item.get("last_live_observed_at"))
        live_at = max(prev_live_at, occurred_at) if prev_live_at is not None else occurred_at
        item: dict[str, Any] = {
            "id": task_id,
            "kind": kind,
            "status": task_status,
            "description": raw["description"][:512] if isinstance(raw.get("description"), str) else None,
            "first_observed_at": previous_item.get("first_observed_at") or occurred_at.isoformat(),
            "last_live_observed_at": live_at.isoformat(),
        }
        if raw.get("internal") is True or (raw.get("internal") is None and previous_item.get("internal") is True):
            item["internal"] = True
        _copy_delegation_item_metadata(item, raw, previous_item)
        tool_call_id = raw.get("parent_tool_call_id") or previous_item.get("parent_tool_call_id")
        if isinstance(tool_call_id, str) and 0 < len(tool_call_id) <= 256:
            item["parent_tool_call_id"] = tool_call_id
        native_child_id = raw.get("native_child_id")
        if isinstance(native_child_id, str) and 0 < len(native_child_id) <= 256:
            item["native_child_id"] = native_child_id
        native_child_source_path = raw.get("native_child_source_path")
        if isinstance(native_child_source_path, str) and 0 < len(native_child_source_path) <= 2048:
            item["native_child_source_path"] = native_child_source_path
        if isinstance(registered_at, str):
            item["registered_at"] = registered_at
        progress = raw.get("native_progress")
        if isinstance(progress, Mapping):
            item["native_progress"] = SessionDelegationProgress.model_validate(progress).model_dump(mode="json", exclude_none=True)
        elif previous_item.get("native_progress") is not None:
            item["native_progress"] = previous_item["native_progress"]
        return item

    def _append_delegation_head_fact(
        *,
        coordinate: tuple[str, str],
        value: dict[str, Any],
        raw_source: str,
        run_id: str,
        session_id: str,
        occurred_at: datetime,
        valid_until: datetime,
        dedupe_key: str,
        raw_locator: str,
    ) -> None:
        nonlocal facts
        if len(canonical_value_json(value).encode()) > MAX_DELEGATION_VALUE_JSON_BYTES:
            return
        prior_by_run[coordinate] = value
        facts = [
            existing
            for existing in facts
            if not (
                existing.family == "delegation"
                and existing.subject_key == f"run:{run_id}"
                and existing.source == raw_source
                and existing.source_epoch == run_id
            )
        ]
        facts.append(
            ReducerFact(
                family="delegation",
                subject_key=f"run:{run_id}",
                source=raw_source,
                source_epoch=run_id,
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=canonical_evidence_hash(value),
                value=value,
                observed_at=occurred_at,
                session_id=session_id,
                valid_until=valid_until,
                raw_locator=raw_locator[:1024],
            )
        )

    # One source observation may report a registry and an exact child edge.
    # Reduce both independently, with the edge following its own snapshot.
    for event, lane in (
        (event, lane)
        for event in sorted(events, key=lambda item: item.occurred_at)
        for lane in ("delegation", "delegation_update")
        if isinstance((event.payload or {}).get(lane), Mapping)
    ):
        if event.kind not in {"phase_signal", "delegation_signal"} or event.session_id is None or event.run_id is None:
            continue
        snapshot = (event.payload or {}).get("delegation") if lane == "delegation" else None
        update = (event.payload or {}).get("delegation_update") if lane == "delegation_update" else None
        session_id, run_id = str(event.session_id), str(event.run_id)
        bound = connection.execute(
            select(run_table.c.id)
            .select_from(run_table.join(thread_table, thread_table.c.id == run_table.c.thread_id))
            .where(run_table.c.id == run_id, thread_table.c.session_id == session_id)
        ).scalar_one_or_none()
        if bound is None:
            continue
        raw_observed = (snapshot if isinstance(snapshot, Mapping) else update).get("observed_at")
        try:
            occurred_at = _as_aware_utc(
                datetime.fromisoformat(raw_observed.replace("Z", "+00:00"))
                if isinstance(raw_observed, str)
                else raw_observed
                if isinstance(raw_observed, datetime)
                else event.occurred_at
            )
        except ValueError:
            continue
        if occurred_at is None or occurred_at > _as_aware_utc(event.occurred_at):
            continue
        raw_source = str(event.source or "runtime_event").strip() or "runtime_event"
        coordinate = (raw_source, run_id)
        if coordinate not in prior_by_run:
            previous = connection.execute(
                select(head_table.c.value_json).where(
                    head_table.c.family == "delegation",
                    head_table.c.subject_key == f"run:{run_id}",
                    head_table.c.source == raw_source,
                    head_table.c.source_epoch == run_id,
                )
            ).scalar_one_or_none()
            prior_by_run[coordinate] = json.loads(previous) if previous else {}
        prior = prior_by_run[coordinate]
        if not isinstance(snapshot, Mapping):
            if str(event.provider) != "claude":
                continue
            raw_item = update.get("item")
            operation = update.get("operation")
            source_event = update.get("source_event")
            if source_event == "ClaudeModState" and operation == "sync_agents":
                raw_agent_items = update.get("items")
                if not isinstance(raw_agent_items, list) or len(raw_agent_items) > _DELEGATION_COUNT_LIMIT:
                    continue
                prior_observed = _parse_iso_utc(prior.get("observed_at"))
                if prior_observed is not None and occurred_at < prior_observed:
                    continue
                if prior_observed is not None and occurred_at == prior_observed:
                    occurred_at = prior_observed + timedelta(microseconds=1)
                previous_items = {
                    item["id"]: item for item in prior.get("items", []) or [] if isinstance(item, dict) and isinstance(item.get("id"), str)
                }
                incoming_agents: list[dict[str, Any]] = []
                retired_agents: list[dict[str, Any]] = []
                seen_ids: set[str] = set()
                invalid_sync = False
                for raw in raw_agent_items:
                    if not isinstance(raw, Mapping):
                        invalid_sync = True
                        break
                    try:
                        item = _normalize_delegation_item(
                            raw,
                            occurred_at=occurred_at,
                            previous_items=previous_items,
                            allowed_kinds=frozenset({"subagent", "teammate"}),
                        )
                    except ValueError:
                        invalid_sync = True
                        break
                    if item is None:
                        invalid_sync = True
                        break
                    if item["id"] in seen_ids:
                        continue
                    seen_ids.add(item["id"])
                    incoming_agents.append(item)
                if invalid_sync:
                    continue
                prior_items = [dict(it) for it in (prior.get("items") or []) if isinstance(it, Mapping)]
                # Per-item freshness: sync_agents only observes agents, so non-agent items
                # carried forward from an older complete registry must expire on their own
                # clock instead of having their life extended forever by agent ticks.
                item_expiry_cutoff = occurred_at - timedelta(milliseconds=_DELEGATION_DEFAULT_FRESHNESS_MS)
                preserved_non_agents: list[dict[str, Any]] = []
                for it in prior_items:
                    if it.get("kind") in {"subagent", "teammate"}:
                        continue
                    item_live = _parse_iso_utc(it.get("last_live_observed_at")) or _parse_iso_utc(it.get("first_observed_at"))
                    if item_live is not None and item_live < item_expiry_cutoff:
                        continue
                    preserved_non_agents.append(it)
                prior_agents = [it for it in prior_items if it.get("kind") in {"subagent", "teammate"}]
                for pa in prior_agents:
                    pa_id = pa.get("id")
                    if not isinstance(pa_id, str) or pa_id in seen_ids:
                        continue
                    reg_or_first = _parse_iso_utc(pa.get("registered_at")) or _parse_iso_utc(pa.get("first_observed_at"))
                    if reg_or_first is not None and reg_or_first > occurred_at:
                        incoming_agents.append(pa)
                    else:
                        retired_agents.append(_terminal_delegation_record(pa, status="completed", ended_at=occurred_at))
                merged_items = preserved_non_agents + incoming_agents
                if not merged_items and not prior_items and not retired_agents:
                    continue
                # Reversible retirement: any id reported active again leaves recent_items.
                active_ids = {it["id"] for it in merged_items if isinstance(it.get("id"), str)}
                prior_recent = [
                    dict(it) for it in (prior.get("recent_items") or []) if isinstance(it, Mapping) and it.get("id") not in active_ids
                ]
                recent_items = _merge_recent_delegation_items(prior_recent, retired_agents)
                active_count, kinds = _delegation_active_summary(merged_items)
                fresh_valid_until = occurred_at + timedelta(milliseconds=_DELEGATION_DEFAULT_FRESHNESS_MS)
                prior_valid_until = _parse_iso_utc(prior.get("valid_until"))
                valid_until = (
                    max(prior_valid_until, fresh_valid_until) if active_count > 0 and prior_valid_until is not None else fresh_valid_until
                )
                value = {
                    "authority_class": "provider_runtime",
                    "provider": str(event.provider),
                    "session_id": session_id,
                    "run_id": run_id,
                    "count": active_count,
                    "kinds": kinds,
                    "items": merged_items,
                    "recent_items": recent_items,
                    "source": raw_source,
                    "observed_at": occurred_at.isoformat(),
                    "valid_until": valid_until.isoformat(),
                }
                _append_delegation_head_fact(
                    coordinate=coordinate,
                    value=value,
                    raw_source=raw_source,
                    run_id=run_id,
                    session_id=session_id,
                    occurred_at=occurred_at,
                    valid_until=valid_until,
                    dedupe_key=hashlib.sha256(f"runtime-delegation:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest(),
                    raw_locator=f"runtime:{raw_source}:{event.dedupe_key}",
                )
                continue
            if source_event in {"TaskCreated", "TaskCompleted"}:
                if (
                    not isinstance(raw_item, Mapping)
                    or not isinstance(raw_item.get("id"), str)
                    or not 0 < len(raw_item["id"].strip()) <= 256
                    or not isinstance(raw_item.get("kind"), str)
                    or not 0 < len(raw_item["kind"].strip()) <= 32
                    or not isinstance(raw_item.get("status"), str)
                    or not 0 < len(raw_item["status"].strip()) <= 32
                ):
                    continue
                if source_event == "TaskCreated" and (
                    operation != "observe" or update.get("membership") not in {"upsert", "existing_exact_link_only"}
                ):
                    continue
                if source_event == "TaskCompleted" and operation != "remove":
                    continue
                prior_observed = _parse_iso_utc(prior.get("observed_at"))
                if prior_observed is not None and occurred_at < prior_observed:
                    continue
                if prior_observed is not None and occurred_at == prior_observed:
                    occurred_at = prior_observed + timedelta(microseconds=1)
                task_id = raw_item["id"].strip()
                kind = raw_item["kind"].strip()
                task_status = raw_item["status"].strip()
                current_items = [dict(it) for it in (prior.get("items") or []) if isinstance(it, Mapping)]
                recent_items = [dict(it) for it in (prior.get("recent_items") or []) if isinstance(it, Mapping)]
                if source_event == "TaskCreated":
                    existing_idx = next((idx for idx, it in enumerate(current_items) if it.get("id") == task_id), None)
                    prev_item = current_items[existing_idx] if existing_idx is not None else {}
                    description = (
                        raw_item["description"][:512] if isinstance(raw_item.get("description"), str) else prev_item.get("description")
                    )
                    upserted = {
                        "id": task_id,
                        "kind": kind,
                        "status": task_status,
                        "description": description,
                        "first_observed_at": prev_item.get("first_observed_at") or occurred_at.isoformat(),
                        "last_live_observed_at": occurred_at.isoformat(),
                    }
                    if raw_item.get("internal") is True or (raw_item.get("internal") is None and prev_item.get("internal") is True):
                        upserted["internal"] = True
                    _copy_delegation_item_metadata(upserted, raw_item, prev_item)
                    recent_items = [it for it in recent_items if it.get("id") != task_id]
                    if existing_idx is not None:
                        current_items[existing_idx] = upserted
                    elif len(current_items) < _DELEGATION_COUNT_LIMIT:
                        current_items.append(upserted)
                else:
                    matched_idx = next((idx for idx, it in enumerate(current_items) if it.get("id") == task_id), None)
                    prev_item = current_items.pop(matched_idx) if matched_idx is not None else {}
                    description = (
                        raw_item["description"][:512] if isinstance(raw_item.get("description"), str) else prev_item.get("description")
                    )
                    terminal = {
                        "id": task_id,
                        "kind": prev_item.get("kind") or kind,
                        "status": "completed",
                        "description": description,
                        "first_observed_at": prev_item.get("first_observed_at") or occurred_at.isoformat(),
                        "ended_at": occurred_at.isoformat(),
                    }
                    if raw_item.get("internal") is True or (raw_item.get("internal") is None and prev_item.get("internal") is True):
                        terminal["internal"] = True
                    _copy_delegation_item_metadata(terminal, raw_item, prev_item)
                    recent_items = [it for it in recent_items if it.get("id") != task_id]
                    recent_items.append(terminal)
                    recent_items = recent_items[-_DELEGATION_COUNT_LIMIT:]
                active_count, kinds = _delegation_active_summary(current_items)
                valid_until = occurred_at + timedelta(milliseconds=_DELEGATION_DEFAULT_FRESHNESS_MS)
                value = {
                    "authority_class": "provider_runtime",
                    "provider": str(event.provider),
                    "session_id": session_id,
                    "run_id": run_id,
                    "count": active_count,
                    "kinds": kinds,
                    "items": current_items,
                    "recent_items": recent_items or None,
                    "source": raw_source,
                    "observed_at": occurred_at.isoformat(),
                    "valid_until": valid_until.isoformat(),
                }
                _append_delegation_head_fact(
                    coordinate=coordinate,
                    value=value,
                    raw_source=raw_source,
                    run_id=run_id,
                    session_id=session_id,
                    occurred_at=occurred_at,
                    valid_until=valid_until,
                    dedupe_key=hashlib.sha256(f"runtime-delegation:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest(),
                    raw_locator=f"runtime:{raw_source}:{event.dedupe_key}",
                )
                continue

            valid_source_event = (
                (
                    source_event in {"SubagentStart", "PreToolUse", "PostToolUse", "PostToolUseFailure"}
                    or (source_event == "SubagentStop" and isinstance(raw_item, Mapping) and raw_item.get("status") == "waiting")
                )
                if operation == "observe"
                else source_event == "SubagentStop"
            )
            if (
                update.get("membership") != "existing_exact_link_only"
                or operation not in {"observe", "remove"}
                or not valid_source_event
                or not isinstance(raw_item, Mapping)
                or not isinstance(raw_item.get("id"), str)
                or not 0 < len(raw_item["id"]) <= 256
                or not isinstance(raw_item.get("status"), str)
                or not 0 < len(raw_item["status"]) <= 32
                or raw_item.get("kind") != "subagent"
                or raw_item.get("id") != update.get("source_agent_id")
            ):
                continue
            agent_id = raw_item["id"]
            clean_item: dict[str, Any] = dict(raw_item)
            clean_item["id"] = agent_id
            clean_item["kind"] = "subagent"
            clean_item["status"] = raw_item["status"]
            if clean_item.get("internal") is None:
                clean_item.pop("internal", None)
            if isinstance(raw_item.get("description"), str):
                clean_item["description"] = raw_item["description"][:512]
            _copy_delegation_item_metadata(clean_item, raw_item)
            tool_call_id = raw_item.get("parent_tool_call_id")
            if tool_call_id is not None:
                if isinstance(tool_call_id, str) and 0 < len(tool_call_id) <= 256:
                    clean_item["parent_tool_call_id"] = tool_call_id
                else:
                    clean_item.pop("parent_tool_call_id", None)
            progress = raw_item.get("native_progress")
            if progress is not None:
                if not isinstance(progress, Mapping):
                    continue
                try:
                    clean_item["native_progress"] = SessionDelegationProgress.model_validate(progress).model_dump(
                        mode="json", exclude_none=True
                    )
                except ValueError:
                    continue
            agent_coordinate = (raw_source, run_id, agent_id)
            subject_key = f"run:{run_id}:agent:{agent_id}"
            if operation == "remove":
                removed_lifecycle_agents[agent_coordinate] = occurred_at
                lifecycle_by_agent[agent_coordinate] = {
                    "operation": "remove",
                    "observed_at": occurred_at.isoformat(),
                }
                facts = [
                    existing
                    for existing in facts
                    if not (
                        existing.family == "delegation_lifecycle"
                        and existing.subject_key == subject_key
                        and existing.source == raw_source
                        and existing.source_epoch == run_id
                        and existing.value.get("operation") == "observe"
                        and existing.value.get("source_event") in {"PreToolUse", "PostToolUse", "PostToolUseFailure", "SubagentStop"}
                    )
                ]
            else:
                if agent_coordinate not in lifecycle_by_agent:
                    existing_lifecycle = connection.execute(
                        select(head_table.c.value_json).where(
                            head_table.c.family == "delegation_lifecycle",
                            head_table.c.subject_key == subject_key,
                            head_table.c.source == raw_source,
                            head_table.c.source_epoch == run_id,
                        )
                    ).scalar_one_or_none()
                    try:
                        decoded_lifecycle = json.loads(existing_lifecycle) if existing_lifecycle else {}
                    except (TypeError, ValueError, json.JSONDecodeError):
                        decoded_lifecycle = {}
                    lifecycle_by_agent[agent_coordinate] = decoded_lifecycle if isinstance(decoded_lifecycle, dict) else {}
                existing_payload = lifecycle_by_agent[agent_coordinate]
                if source_event in {"PreToolUse", "PostToolUse", "PostToolUseFailure", "SubagentStop"}:
                    if agent_coordinate not in removed_lifecycle_agents:
                        removed_at: datetime | None = None
                        if existing_payload.get("operation") == "remove":
                            raw_removed_at = existing_payload.get("observed_at")
                            if isinstance(raw_removed_at, str):
                                try:
                                    removed_at = datetime.fromisoformat(raw_removed_at.replace("Z", "+00:00"))
                                except ValueError:
                                    removed_at = occurred_at
                            else:
                                removed_at = occurred_at
                        removed_lifecycle_agents[agent_coordinate] = removed_at
                    removed_at = removed_lifecycle_agents[agent_coordinate]
                    if removed_at is not None:
                        prior_observed_raw = prior.get("observed_at")
                        prior_observed: datetime | None = None
                        if isinstance(prior_observed_raw, str):
                            try:
                                prior_observed = datetime.fromisoformat(prior_observed_raw.replace("Z", "+00:00"))
                            except ValueError:
                                prior_observed = None
                        if prior_observed is None or prior_observed <= removed_at:
                            continue

                existing_item = (
                    existing_payload.get("item")
                    if existing_payload.get("operation") == "observe" and isinstance(existing_payload.get("item"), Mapping)
                    else {}
                )
                prior_item = next(
                    (
                        it
                        for it in (prior.get("items") or [])
                        if isinstance(it, Mapping) and it.get("kind") == "subagent" and it.get("id") == agent_id
                    ),
                    {},
                )
                fallback_item: dict[str, Any] = {**dict(prior_item), **dict(existing_item)}
                if not isinstance(clean_item.get("description"), str) and isinstance(fallback_item.get("description"), str):
                    clean_item["description"] = fallback_item["description"][:512]
                if "parent_tool_call_id" not in clean_item and isinstance(fallback_item.get("parent_tool_call_id"), str):
                    fallback_tci = fallback_item["parent_tool_call_id"]
                    if 0 < len(fallback_tci) <= 256:
                        clean_item["parent_tool_call_id"] = fallback_tci
                _copy_delegation_item_metadata(clean_item, raw_item, fallback_item)

                prior_progress = prior_item.get("native_progress") if isinstance(prior_item.get("native_progress"), Mapping) else {}
                existing_progress = (
                    existing_item.get("native_progress") if isinstance(existing_item.get("native_progress"), Mapping) else {}
                )
                merged_progress: dict[str, Any] = dict(prior_progress)
                prior_progress_at = _parse_iso_utc(prior_progress.get("observed_at"))
                existing_progress_at = _parse_iso_utc(existing_progress.get("observed_at"))
                if existing_progress:
                    if prior_progress_at is not None and existing_progress_at is not None and prior_progress_at > existing_progress_at:
                        for key in ("current_tool", "last_intent", "tool_count"):
                            if key in existing_progress and key not in prior_progress:
                                merged_progress[key] = existing_progress[key]
                    else:
                        merged_progress.update(existing_progress)
                raw_progress = raw_item.get("native_progress") if isinstance(raw_item.get("native_progress"), Mapping) else None
                if raw_progress is not None and not raw_progress.get("current_tool"):
                    merged_progress.pop("current_tool", None)
                incoming_progress = clean_item.get("native_progress")
                if isinstance(incoming_progress, Mapping):
                    merged_progress.update(incoming_progress)
                if source_event == "PreToolUse" and (raw_progress is None or raw_progress.get("tool_count") is None):
                    prev_count = merged_progress.get("tool_count")
                    merged_progress["tool_count"] = (prev_count if type(prev_count) is int and prev_count >= 0 else 0) + 1
                if merged_progress:
                    try:
                        clean_item["native_progress"] = SessionDelegationProgress.model_validate(merged_progress).model_dump(
                            mode="json", exclude_none=True
                        )
                    except ValueError:
                        pass

                facts = [
                    existing
                    for existing in facts
                    if not (
                        existing.family == "delegation_lifecycle"
                        and existing.subject_key == subject_key
                        and existing.source == raw_source
                        and existing.source_epoch == run_id
                    )
                ]
            value = {
                "authority_class": "provider_runtime",
                "provider": str(event.provider),
                "session_id": session_id,
                "run_id": run_id,
                "source": raw_source,
                "observed_at": occurred_at.isoformat(),
                "operation": operation,
                "item": clean_item,
                "source_event": source_event,
            }
            if len(canonical_value_json(value).encode()) > MAX_VALUE_JSON_BYTES:
                continue
            if operation == "observe":
                lifecycle_by_agent[agent_coordinate] = value
            dedupe_key = hashlib.sha256(f"runtime-delegation-edge:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest()
            facts.append(
                ReducerFact(
                    family="delegation_lifecycle",
                    subject_key=subject_key,
                    source=raw_source,
                    source_epoch=run_id,
                    source_seq=None,
                    dedupe_key=dedupe_key,
                    evidence_hash=canonical_evidence_hash(value),
                    value=value,
                    observed_at=occurred_at,
                    session_id=session_id,
                    raw_locator=f"runtime:{raw_source}:{event.dedupe_key}"[:1024],
                )
            )
            continue
        previous_items = {
            item["id"]: item for item in prior.get("items", []) or [] if isinstance(item, dict) and isinstance(item.get("id"), str)
        }
        kinds: dict[str, int] = {}
        items: list[dict[str, Any]] | None = None
        raw_items = snapshot.get("items")
        if isinstance(raw_items, list):
            # Reject an oversized or malformed registry rather than manufacture
            # an authoritative empty observation from an invalid producer.
            if len(raw_items) > _DELEGATION_COUNT_LIMIT:
                continue
            items = []
            seen: set[str] = set()
            invalid = False
            for raw in raw_items:
                if not isinstance(raw, Mapping):
                    invalid = True
                    break
                try:
                    item = _normalize_delegation_item(raw, occurred_at=occurred_at, previous_items=previous_items)
                except ValueError:
                    invalid = True
                    break
                if item is None:
                    invalid = True
                    break
                if item["id"] in seen:
                    continue
                seen.add(item["id"])
                items.append(item)
            if invalid:
                continue
            # Out-of-order protection: if a terminal task-notification already landed at or
            # after this delayed snapshot's timestamp, retire those items immediately while
            # never allowing older notifications to evict newer live observations.
            retired_from_notifs: list[dict[str, Any]] = []
            if items:
                by_task_id, by_tool_use_id = _recent_terminal_task_notifications(
                    connection,
                    session_id=session_id,
                    since=occurred_at - _DELEGATION_TERMINAL_CLOCK_SKEW,
                )
                if by_task_id or by_tool_use_id:
                    remaining_items: list[dict[str, Any]] = []
                    for it in items:
                        hit = _lookup_terminal_task_notification(
                            it,
                            by_task_id=by_task_id,
                            by_tool_use_id=by_tool_use_id,
                        )
                        if hit is None:
                            remaining_items.append(it)
                            continue
                        notif_at, norm_status, summary = hit
                        retired_from_notifs.append(
                            _terminal_delegation_record(
                                it,
                                status=norm_status,
                                ended_at=notif_at,
                                fallback_description=summary,
                            )
                        )
                    items = remaining_items
            count, kinds = _delegation_active_summary(items)
        else:
            retired_from_notifs = []
            raw_kinds = snapshot.get("kinds")
            if isinstance(raw_kinds, Mapping):
                for kind, amount in list(raw_kinds.items())[:_DELEGATION_KIND_LIMIT]:
                    if isinstance(kind, str) and kind and type(amount) is int and 0 < amount <= _DELEGATION_COUNT_LIMIT:
                        kinds[kind] = amount
            raw_count = snapshot.get("count")
            count = raw_count if type(raw_count) is int and 0 <= raw_count <= _DELEGATION_COUNT_LIMIT else sum(kinds.values())
        recent_items = None
        raw_recent = snapshot.get("recent_items")
        if isinstance(raw_recent, list) and len(raw_recent) <= _DELEGATION_COUNT_LIMIT:
            recent_items = []
            for raw in raw_recent:
                if not isinstance(raw, Mapping) or raw.get("status") not in {"completed", "failed", "cancelled", "aborted"}:
                    continue
                if any(
                    not isinstance(raw.get(key), str) or not raw[key].strip() or len(raw[key]) > bound
                    for key, bound in (("id", 256), ("kind", 32))
                ):
                    continue
                fields = {
                    key: raw[key]
                    for key in (
                        "id",
                        "kind",
                        "status",
                        "description",
                        "agent_type",
                        "model",
                        "is_fork",
                        "parent_agent_id",
                        "spawn_depth",
                        "registered_at",
                        "ended_at",
                        "native_progress",
                    )
                    if key in raw
                }
                try:
                    terminal = SessionDelegationTaskResponse.model_validate(fields).model_dump(mode="json", exclude_none=True)
                except ValueError:
                    continue
                terminal["first_observed_at"] = occurred_at.isoformat()
                _copy_delegation_item_metadata(terminal, raw)
                for key, bound in (("parent_tool_call_id", 256), ("native_child_id", 256), ("native_child_source_path", 2048)):
                    if isinstance(raw.get(key), str) and 0 < len(raw[key]) <= bound:
                        terminal[key] = raw[key]
                recent_items.append(terminal)
            if raw_recent and not recent_items:
                recent_items = None
        # Reversible retirement: keep prior terminal items that are still absent
        # from the new active registry, dropping any id that re-opened.
        active_snapshot_ids = {it["id"] for it in (items or []) if isinstance(it.get("id"), str)}
        prior_recent_snapshot = [
            dict(it) for it in (prior.get("recent_items") or []) if isinstance(it, Mapping) and it.get("id") not in active_snapshot_ids
        ]
        if recent_items is not None:
            filtered_snapshot_recent = [it for it in recent_items if it.get("id") not in active_snapshot_ids]
            recent_items = _merge_recent_delegation_items(prior_recent_snapshot, filtered_snapshot_recent + retired_from_notifs)
        elif prior_recent_snapshot or retired_from_notifs:
            recent_items = _merge_recent_delegation_items(prior_recent_snapshot, retired_from_notifs)
        raw_freshness = snapshot.get("freshness_ms")
        freshness_ms = (
            raw_freshness
            if type(raw_freshness) is int and 0 < raw_freshness <= _DELEGATION_DEFAULT_FRESHNESS_MS
            else _DELEGATION_DEFAULT_FRESHNESS_MS
        )
        valid_until = occurred_at + timedelta(milliseconds=freshness_ms)
        value = {
            "authority_class": "provider_runtime",
            "provider": str(event.provider),
            "session_id": session_id,
            "run_id": run_id,
            "count": count,
            "kinds": kinds,
            "items": items,
            "recent_items": recent_items,
            "source": raw_source,
            "observed_at": occurred_at.isoformat(),
            "valid_until": valid_until.isoformat(),
        }
        # The producer's statement that its own loop is blocked on this work
        # (an open Antigravity prompt waits for every worker to report back),
        # not merely running beside it.
        if snapshot.get("blocks_parent") is True and count > 0:
            value["blocks_parent"] = True
        # An invalid registry must not poison the enclosing parent activity
        # batch or renew the previous observation. Never truncate it to fit.
        if len(canonical_value_json(value).encode()) > MAX_DELEGATION_VALUE_JSON_BYTES:
            continue
        if not prior.get("observed_at") or occurred_at >= datetime.fromisoformat(prior["observed_at"].replace("Z", "+00:00")):
            prior_by_run[coordinate] = value
        dedupe_key = hashlib.sha256(f"runtime-delegation:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest()
        facts.append(
            ReducerFact(
                family="delegation",
                subject_key=f"run:{run_id}",
                source=raw_source,
                source_epoch=run_id,
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=canonical_evidence_hash(value),
                value=value,
                observed_at=occurred_at,
                session_id=session_id,
                valid_until=valid_until,
                raw_locator=f"runtime:{raw_source}:{event.dedupe_key}"[:1024],
            )
        )
    return facts


def _canonical_decimal_str(value: Any) -> str | None:
    """Format finite numbers as decimal strings so FactHead canonical JSON forbids floats cleanly."""
    if not isinstance(value, (int, float)) or isinstance(value, bool):
        return None
    numeric = float(value)
    if not math.isfinite(numeric):
        return None
    formatted = f"{numeric:.6f}".rstrip("0").rstrip(".")
    return "0" if formatted in {"", "-0"} else formatted


def _sanitize_runtime_usage(raw: Mapping[str, Any]) -> dict[str, Any] | None:
    out: dict[str, Any] = {}
    raw_ctx = raw.get("context")
    if isinstance(raw_ctx, Mapping):
        ctx: dict[str, Any] = {}
        if type(raw_ctx.get("tokens")) is int and raw_ctx["tokens"] >= 0:
            ctx["tokens"] = raw_ctx["tokens"]
        if type(raw_ctx.get("window")) is int and raw_ctx["window"] > 0:
            ctx["window"] = raw_ctx["window"]
        if type(raw_ctx.get("compaction_threshold")) is int and raw_ctx["compaction_threshold"] > 0:
            ctx["compaction_threshold"] = raw_ctx["compaction_threshold"]
        if type(raw_ctx.get("auto_compact_window")) is int and raw_ctx["auto_compact_window"] > 0:
            ctx["auto_compact_window"] = raw_ctx["auto_compact_window"]
        pct = _canonical_decimal_str(raw_ctx.get("percent"))
        if pct is not None:
            ctx["percent"] = pct
        if ctx:
            out["context"] = ctx
    cost = _canonical_decimal_str(raw.get("cost_usd"))
    if cost is not None:
        out["cost_usd"] = cost
    if type(raw.get("started_at")) is int and raw["started_at"] >= 0:
        out["started_at"] = raw["started_at"]
    if type(raw.get("cumulative_duration_ms")) is int and raw["cumulative_duration_ms"] >= 0:
        out["cumulative_duration_ms"] = raw["cumulative_duration_ms"]
    raw_limits = raw.get("rate_limits")
    if isinstance(raw_limits, list):
        limits: list[dict[str, Any]] = []
        for item in raw_limits[:8]:
            if not isinstance(item, Mapping):
                continue
            kind = str(item.get("kind") or "").strip()[:64]
            if not kind:
                continue
            entry: dict[str, Any] = {"kind": kind}
            pct_used = _canonical_decimal_str(item.get("percent_used"))
            if pct_used is not None:
                entry["percent_used"] = pct_used
            resets = item.get("resets_at")
            if isinstance(resets, str) and resets.strip():
                entry["resets_at"] = resets.strip()[:64]
            limits.append(entry)
        if limits:
            out["rate_limits"] = limits
    return out or None


def _sanitize_runtime_crons(raw_crons: list[Any]) -> list[dict[str, Any]]:
    bounded: list[dict[str, Any]] = []
    for cron in raw_crons[:32]:
        if not isinstance(cron, Mapping):
            continue
        cron_id = str(cron.get("id") or "").strip()[:256]
        schedule = str(cron.get("schedule") or "").strip()[:64]
        if not cron_id or not schedule:
            continue
        item: dict[str, Any] = {
            "id": cron_id,
            "schedule": schedule,
            "recurring": bool(cron.get("recurring")),
        }
        prompt = cron.get("prompt")
        if isinstance(prompt, str) and prompt.strip():
            item["prompt"] = prompt.strip()[:256]
        bounded.append(item)
    return bounded


# A session's newest turn failures its provider reported outside its transcript.
_RUNTIME_FAILURES_KEPT = 8


def _sanitize_runtime_failure(raw: Mapping[str, Any], *, occurred_at: datetime) -> dict[str, Any] | None:
    error = str(raw.get("error") or "").strip()[:2000]
    if not error:
        return None
    failure: dict[str, Any] = {"at": occurred_at.isoformat(), "error": error}
    for key, limit in (("details", 2000), ("error_type", 64)):
        value = str(raw.get(key) or "").strip()[:limit]
        if value:
            failure[key] = value
    return failure


def runtime_failure_facts(runtime_meta: object) -> list[dict[str, Any]]:
    """The turn failures a provider reported by hook, served as ``step.api_error`` facts.

    Claude reports some failed turns (a rejected key or sign-in) only through
    its StopFailure hook, never in its transcript. Served beside the transcript's
    facts, with no source position, they reach the session headline and the
    timeline through the same path as a transcript's own API error.
    """

    if isinstance(runtime_meta, str):
        try:
            runtime_meta = json.loads(runtime_meta)
        except ValueError:
            return []
    if not isinstance(runtime_meta, Mapping):
        return []
    facts: list[dict[str, Any]] = []
    for failure in runtime_meta.get("provider_failures") or []:
        if not isinstance(failure, Mapping) or not failure.get("at") or not failure.get("error"):
            continue
        payload = {key: failure[key] for key in ("error", "details", "error_type") if failure.get(key)}
        payload["terminal"] = True
        payload["source"] = "hook"
        facts.append(
            {
                "kind": "step.api_error",
                "at": str(failure["at"]),
                "source_epoch": "hook",
                "source_position": None,
                "payload": payload,
                "commit_seq": "0",
            }
        )
    return facts


def _runtime_meta_facts(connection, *, events: list[Any]) -> list[ReducerFact]:
    """Store live session usage, crons, and permission mode without mutating branch readiness."""
    head_table = FactHead.__table__
    candidate_events: list[Any] = []
    session_ids: set[str] = set()
    for event in sorted(events, key=lambda item: _as_aware_utc(item.occurred_at) or datetime.min.replace(tzinfo=UTC)):
        if event.session_id is None:
            continue
        payload = event.payload or {}
        if not isinstance(payload, Mapping):
            continue
        has_usage = isinstance(payload.get("session_usage"), Mapping)
        has_crons = isinstance(payload.get("session_crons"), list)
        has_mode = isinstance(payload.get("permission_mode"), str) and bool(payload["permission_mode"].strip())
        has_failure = isinstance(payload.get("provider_failure"), Mapping)
        if has_usage or has_crons or has_mode or has_failure:
            candidate_events.append(event)
            session_ids.add(str(event.session_id))
    if not candidate_events:
        return []

    state_by_session: dict[str, dict[str, Any]] = {}
    for row in connection.execute(
        select(head_table.c.session_id, head_table.c.value_json).where(
            head_table.c.family == "runtime_meta",
            head_table.c.subject_key.in_([f"session:{sid}" for sid in session_ids]),
            head_table.c.source == "runtime_meta",
            head_table.c.source_epoch == "",
        )
    ).mappings():
        try:
            decoded = json.loads(row["value_json"])
        except (TypeError, ValueError, json.JSONDecodeError):
            continue
        if isinstance(decoded, dict):
            state_by_session[str(row["session_id"])] = decoded

    dirty: dict[str, tuple[datetime, str]] = {}
    for event in candidate_events:
        occurred_at = _as_aware_utc(event.occurred_at)
        if occurred_at is None:
            continue
        session_id = str(event.session_id)
        payload = event.payload or {}
        state = dict(state_by_session.get(session_id) or {})
        changed = False

        raw_usage = payload.get("session_usage")
        if isinstance(raw_usage, Mapping):
            clean_usage = _sanitize_runtime_usage(raw_usage)
            existing_usage_at = _parse_iso_utc(state.get("session_usage_at"))
            if clean_usage is not None and (existing_usage_at is None or occurred_at >= existing_usage_at):
                state["session_usage"] = clean_usage
                state["session_usage_at"] = occurred_at.isoformat()
                changed = True

        raw_crons = payload.get("session_crons")
        if isinstance(raw_crons, list):
            clean_crons = _sanitize_runtime_crons(raw_crons)
            existing_crons_at = _parse_iso_utc(state.get("session_crons_at"))
            if existing_crons_at is None or occurred_at >= existing_crons_at:
                state["session_crons"] = clean_crons
                state["session_crons_at"] = occurred_at.isoformat()
                changed = True

        raw_mode = payload.get("permission_mode")
        if isinstance(raw_mode, str) and raw_mode.strip():
            clean_mode = raw_mode.strip()[:64]
            existing_mode_at = _parse_iso_utc(state.get("permission_mode_at"))
            if existing_mode_at is None or occurred_at >= existing_mode_at:
                state["permission_mode"] = clean_mode
                state["permission_mode_at"] = occurred_at.isoformat()
                changed = True

        raw_failure = payload.get("provider_failure")
        if isinstance(raw_failure, Mapping):
            failure = _sanitize_runtime_failure(raw_failure, occurred_at=occurred_at)
            known = [dict(item) for item in state.get("provider_failures") or [] if isinstance(item, Mapping)]
            if failure is not None and all(item.get("at") != failure["at"] for item in known):
                known.append(failure)
                known.sort(key=lambda item: str(item.get("at")))
                state["provider_failures"] = known[-_RUNTIME_FAILURES_KEPT:]
                changed = True

        if not changed:
            continue
        existing_obs = _parse_iso_utc(state.get("observed_at"))
        latest_obs = occurred_at if existing_obs is None or occurred_at >= existing_obs else existing_obs
        state["session_id"] = session_id
        state["observed_at"] = latest_obs.isoformat()
        state_by_session[session_id] = state
        dirty[session_id] = (latest_obs, str(event.dedupe_key or "-"))

    facts: list[ReducerFact] = []
    for session_id, (observed_at, dedupe_suffix) in dirty.items():
        value = state_by_session[session_id]
        if len(canonical_value_json(value).encode()) > MAX_VALUE_JSON_BYTES:
            continue
        dedupe_key = hashlib.sha256(f"runtime-meta:{session_id}:{dedupe_suffix}:{observed_at.isoformat()}".encode()).hexdigest()
        facts.append(
            ReducerFact(
                family="runtime_meta",
                subject_key=f"session:{session_id}",
                source="runtime_meta",
                source_epoch="",
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=canonical_evidence_hash(value),
                value=value,
                observed_at=observed_at,
                session_id=session_id,
                valid_until=None,
                raw_locator=f"runtime_meta:{session_id}:{dedupe_suffix}"[:1024],
            )
        )
    return facts


# The owner an auth-disabled (trial) instance creates; zerg.services.single_tenant.OSS_DEFAULT_EMAIL.
_OSS_TRIAL_OWNER_EMAIL = "local@zerg"


def _is_oss_trial_owner(row) -> bool:
    return row["provider"] == "local" and str(row["email"]).casefold() == _OSS_TRIAL_OWNER_EMAIL


def _user_dto(row) -> dict[str, Any]:
    return {
        "id": row["id"],
        "email": row["email"],
        "provider": row["provider"],
        "provider_user_id": row["provider_user_id"],
        "cp_user_id": row["cp_user_id"],
        "email_verified": bool(row["email_verified"]),
        "is_active": bool(row["is_active"]),
        "role": str(row["role"]),
        "display_name": row["display_name"],
        "avatar_url": row["avatar_url"],
        "prefs": row["prefs"],
        "context": row["context"] or {},
        "last_login": _encode_datetime(row["last_login"]),
        "created_at": _encode_datetime(row["created_at"]),
        "updated_at": _encode_datetime(row["updated_at"]),
    }


@contextmanager
def _read_snapshot(engine: Engine):
    """Open a real SQLite read transaction under pysqlite legacy mode."""

    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN")
        try:
            yield connection
        finally:
            connection.rollback()


@dataclass(frozen=True, slots=True)
class PreparedHeartbeatEvidence:
    """One heartbeat's evidence, validated and reduced to facts before the writer.

    Extraction checks every fact's identity and canonical hash, which is pure
    CPU (~5 ms for a 181-fact heartbeat) and needs no catalog state, so it
    used to be the largest piece of the writer's hold that had nothing to do
    with the database. catalogd prepares it on another thread and hands the
    writer the result. A refusal is kept as the exception so the writer
    handles it exactly where and how it did when it extracted inline.
    """

    status: str
    facts: tuple[ReducerFact, ...] = ()
    error: Exception | None = None


def prepare_heartbeat_evidence(machine_evidence: dict[str, Any] | None) -> PreparedHeartbeatEvidence:
    try:
        status, facts = _shadow_facts_from_heartbeat(machine_evidence=machine_evidence)
    except (RecursionError, TypeError, ValueError) as exc:
        return PreparedHeartbeatEvidence(status="refused", error=exc)
    return PreparedHeartbeatEvidence(status=status, facts=tuple(facts))


def _prepared_facts(evidence: PreparedHeartbeatEvidence) -> tuple[str, list[ReducerFact]]:
    if evidence.error is not None:
        raise evidence.error
    return evidence.status, list(evidence.facts)


def _apply_shadow_reducer(
    connection,
    *,
    heartbeat: dict[str, Any],
    evidence: PreparedHeartbeatEvidence,
    received_at: datetime,
    commit_seq: int,
) -> dict[str, Any]:
    """Reduce retained schema-v3 evidence without affecting legacy heartbeat writes."""

    timer = _StageTimer("shadow_reducer")
    try:
        with connection.begin_nested():
            evidence_status, facts = _prepared_facts(evidence)
            if evidence_status != "ready":
                return {"status": evidence_status}
            timer.mark("extract_facts")
            reducer_facts, coalesced = coalesce_renewals(connection, facts)
            timer.mark("coalesce_renewals")
            reduced = reduce_fact_batch_setwise(
                connection,
                reducer_facts,
                received_at=received_at,
                commit_seq_override=commit_seq,
            )
            timer.mark("reduce")
            # The reducer was one of three per-fact loops in this transaction.
            # Timing the other two separately answers whether they matter at
            # production fact mixes, rather than assuming they do.
            identity_binding = _bind_control_evidence_identities(connection, facts, device_id=str(heartbeat["device_id"]))
            timer.mark("bind_identities")
            run_terminal = _apply_exact_run_terminal_evidence(connection, facts)
            timer.mark("run_terminal")
            timer.log_if_slow()
            return {
                "status": "applied",
                "changed_heads": reduced.changed_heads,
                "changed_session_ids": sorted(reduced.changed_session_ids),
                "duplicates": reduced.duplicates,
                "coalesced_renewals": coalesced,
                "stale": reduced.stale,
                "conflicts": reduced.conflicts,
                "identity_binding": identity_binding,
                "run_terminal": run_terminal,
            }
    except (DBAPIError, SQLAlchemyError):
        # A database failure here must abort the whole observation, not just its
        # savepoint. This used to swallow the error and let the heartbeat, the
        # lease reconciliation and a failure receipt commit without it -- which
        # was defensible while fact heads were diagnostic. They are served now
        # (`live_catalog_timeline` raises without them), so committing the
        # heartbeat while its reduction rolled back leaves served state diverged
        # from the evidence that produced it, silently and durably.
        raise
    except (RecursionError, TypeError, ValueError) as exc:
        # Malformed external evidence is different in kind: the machine sent
        # something unusable, the database is fine, and refusing the whole
        # heartbeat would let one bad payload block a machine's liveness. Reject
        # the evidence, keep the heartbeat. The route admits evidence fact by
        # fact first, so reaching this means the two validators disagree: name
        # why, or the next one is as invisible as 2026-11-17's.
        logging.getLogger(__name__).warning(
            "catalogd refused heartbeat evidence device=%s reason=%s",
            heartbeat.get("device_id"),
            str(exc).splitlines()[0][:200] if str(exc) else type(exc).__name__,
        )
        return {"status": "failed", "reason": "invalid_evidence"}


def _apply_exact_run_terminal_evidence(connection, facts) -> dict[str, int]:
    """End only the exact durable run named by validated process-exit evidence."""

    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    connection_table = LiveSessionConnection.__table__
    counts = {"ended": 0, "already_ended": 0, "unbound": 0}
    for fact in facts:
        if fact.family != "run":
            continue
        value = fact.value
        run_id = str(value.get("run_id") or "")
        session_id = str(value.get("session_id") or "")
        ended_at = fact.observed_at
        if not run_id or not session_id or ended_at is None:
            counts["unbound"] += 1
            continue
        bound = (
            connection.execute(
                select(run_table.c.ended_at, run_table.c.started_at)
                .select_from(run_table.join(thread_table, thread_table.c.id == run_table.c.thread_id))
                .where(run_table.c.id == run_id, thread_table.c.session_id == session_id)
                .limit(1)
            )
            .mappings()
            .first()
        )
        if bound is None:
            counts["unbound"] += 1
            continue
        if bound["ended_at"] is not None:
            counts["already_ended"] += 1
            continue
        started_at = _as_aware_utc(bound["started_at"])
        terminal_at = max(ended_at, started_at) if started_at is not None else ended_at
        updated = connection.execute(
            update(run_table)
            .where(run_table.c.id == run_id, run_table.c.ended_at.is_(None))
            .values(ended_at=terminal_at, exit_status="process_gone")
        ).rowcount
        if updated != 1:
            counts["already_ended"] += 1
            continue
        connection.execute(
            update(connection_table)
            .where(
                connection_table.c.run_id == run_id,
                connection_table.c.state.in_(("attached", "degraded", "detached")),
            )
            .values(
                state="ended",
                released_at=terminal_at,
                last_health_at=terminal_at,
                can_send_input=0,
                can_interrupt=0,
                can_terminate=0,
                can_tail_output=0,
                can_resume=0,
            )
        )
        counts["ended"] += 1
    return counts


def _bind_control_evidence_identities(connection, facts, *, device_id: str) -> dict[str, int]:
    """Bind adapter UUIDs to an exact live catalog connection and generation.

    A control coordinate is usable only while its exact durable run is open and
    its exact connection has not been released. This is the fencing invariant:
    late evidence may remain auditable in the reducer, but it must never bind a
    released coordinate or replace authority belonging to a newer run.
    """

    from zerg.provider_contract.managed_provider_contracts import contract_for_provider

    connection_table = LiveSessionConnection.__table__
    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    counts = {"bound": 0, "matched": 0, "unbound": 0, "mismatched": 0}
    incoming_generations: dict[tuple[str, str, str, str], set[tuple[str, str]]] = {}
    for fact in facts:
        if fact.family != "control":
            continue
        value = fact.value
        session_id = str(value.get("session_id") or "").strip()
        run_id = str(value.get("run_id") or "").strip()
        provider = str(value.get("provider") or "").strip().lower()
        connection_id = str(value.get("connection_id") or "").strip()
        generation = str(value.get("lease_generation") or "").strip()
        if session_id and run_id and provider and connection_id and generation:
            contract = contract_for_provider(provider)
            if contract is not None:
                incoming_generations.setdefault(
                    (session_id, run_id, provider, contract.control_plane),
                    set(),
                ).add((connection_id, generation))

    def coordinate_rows(where) -> dict[tuple[str, str], dict[str, Any]]:
        return {
            (str(row["run_id"]), str(row["control_plane"])): dict(row)
            for row in connection.execute(
                select(
                    connection_table.c.id,
                    connection_table.c.run_id,
                    connection_table.c.control_plane,
                    thread_table.c.session_id.label("thread_session_id"),
                    run_table.c.provider,
                    connection_table.c.released_at,
                    connection_table.c.state,
                    run_table.c.ended_at,
                    connection_table.c.adapter_connection_id,
                    connection_table.c.lease_generation,
                )
                .select_from(
                    connection_table.join(run_table, run_table.c.id == connection_table.c.run_id).join(
                        thread_table, thread_table.c.id == run_table.c.thread_id
                    )
                )
                .where(connection_table.c.device_id == device_id, where)
            ).mappings()
        }

    # Every control fact's coordinate is read in one statement. It was one
    # SELECT per fact, and a hook scan restates ~70 control facts a minute
    # whether or not anything moved: that loop was the largest stage of a
    # heartbeat that changed nothing (bench_heartbeat_apply.py). (run_id,
    # control_plane) is unique, so a run id selects at most one row per plane
    # and the per-fact predicate becomes a dict lookup plus the session check.
    parsed: list[tuple[ReducerFact, str, str, str, str, Any] | None] = []
    for fact in facts:
        if fact.family != "control":
            continue
        value = fact.value
        try:
            adapter_connection_id = str(UUID(str(value.get("connection_id"))))
            lease_generation = str(UUID(str(value.get("lease_generation"))))
            run_id = str(UUID(str(value.get("run_id"))))
            session_id = str(UUID(str(value.get("session_id"))))
        except (TypeError, ValueError):
            parsed.append(None)
            continue
        contract = contract_for_provider(str(value.get("provider") or "").strip().lower())
        if contract is None:
            parsed.append(None)
            continue
        parsed.append((fact, adapter_connection_id, lease_generation, run_id, session_id, contract))
    run_ids = sorted({item[3] for item in parsed if item is not None})
    coordinates = coordinate_rows(connection_table.c.run_id.in_(run_ids)) if run_ids else {}
    for item in parsed:
        if item is None:
            counts["unbound"] += 1
            continue
        fact, adapter_connection_id, lease_generation, run_id, session_id, contract = item
        value = fact.value
        row = coordinates.get((run_id, contract.control_plane))
        if row is not None and row["thread_session_id"] != session_id:
            row = None
        if row is None:
            counts["unbound"] += 1
            continue
        if str(row["provider"] or "").strip().lower() != str(value.get("provider") or "").strip().lower():
            counts["mismatched"] += 1
            continue
        # Binding is an authority transition, not historical bookkeeping.
        # Once either side of the exact coordinate is terminal, late evidence
        # must not populate it (or make it eligible to compete with a newer
        # run). Keep the fact itself for audit/reducer diagnostics; only the
        # durable identity binding is fenced here.
        if (
            row["ended_at"] is not None
            or row["released_at"] is not None
            or str(row["state"] or "").strip().lower() in {"released", "ended"}
        ):
            counts["mismatched"] += 1
            continue
        current_adapter = str(row["adapter_connection_id"] or "")
        current_generation = str(row["lease_generation"] or "")
        if current_adapter == adapter_connection_id and current_generation == lease_generation:
            counts["matched"] += 1
            continue
        provider_name = str(value.get("provider") or "").strip().lower()
        safe_rebind = (provider_name == "pi" and current_adapter != adapter_connection_id and current_generation != lease_generation) or (
            provider_name == "omp" and current_generation != lease_generation
        )
        if (current_adapter or current_generation) and not safe_rebind:
            counts["mismatched"] += 1
            continue
        target = (str(session_id), str(run_id), str(value.get("provider") or "").strip().lower(), contract.control_plane)
        if len(incoming_generations.get(target, ())) != 1:
            counts["mismatched"] += 1
            continue
        if current_adapter or current_generation:
            if not current_adapter or not current_generation:
                counts["mismatched"] += 1
                continue
            old_subject = f"connection:{current_adapter}:{current_generation}"
            old_observations = list(
                connection.execute(
                    select(FactHead.observed_at).where(
                        FactHead.family == "control",
                        FactHead.subject_key == old_subject,
                        FactHead.session_id == session_id,
                    )
                ).scalars()
            )
            old_observed_at = max(
                (_as_aware_utc(value) for value in old_observations if _as_aware_utc(value) is not None),
                default=None,
            )
            incoming_observed_at = _as_aware_utc(fact.observed_at)
            if old_observed_at is None or incoming_observed_at is None or incoming_observed_at <= old_observed_at:
                counts["mismatched"] += 1
                continue
        collision = connection.execute(
            select(connection_table.c.id)
            .where(
                connection_table.c.id != row["id"],
                or_(
                    connection_table.c.adapter_connection_id == adapter_connection_id,
                    connection_table.c.lease_generation == lease_generation,
                ),
            )
            .limit(1)
        ).scalar_one_or_none()
        if collision is not None:
            counts["mismatched"] += 1
            continue
        updated = connection.execute(
            update(connection_table)
            .where(
                connection_table.c.id == row["id"],
                connection_table.c.adapter_connection_id == row["adapter_connection_id"],
                connection_table.c.lease_generation == row["lease_generation"],
            )
            .values(
                adapter_connection_id=adapter_connection_id,
                lease_generation=lease_generation,
            )
        ).rowcount
        # A later fact for the same coordinate must see this write, as it did
        # when every fact re-read its row.
        coordinates.pop((run_id, contract.control_plane), None)
        coordinates.update(coordinate_rows(connection_table.c.id == row["id"]))
        if updated == 1:
            counts["bound"] += 1
        else:
            counts["mismatched"] += 1
    return counts


def _apply_shadow_parity(
    connection,
    *,
    heartbeat: dict[str, Any],
    evidence: PreparedHeartbeatEvidence,
    managed_leases_present: bool,
    received_at: datetime,
    commit_seq: int,
    known_delta_count: int | None,
) -> tuple[dict[str, Any], int | None]:
    """Persist bounded candidate-level deltas without creating served state."""

    original_delta_count = known_delta_count
    if os.getenv(_SHADOW_PARITY_ENV, "").strip().lower() not in _TRUTHY_ENV:
        return {"status": "disabled"}, known_delta_count
    if not managed_leases_present:
        return {"status": "legacy_unavailable"}, known_delta_count
    try:
        with connection.begin_nested():
            evidence_status, facts = _prepared_facts(evidence)
            if evidence_status != "ready":
                return {"status": evidence_status}, known_delta_count
            candidates = {
                (fact.family, fact.subject_key, fact.source, fact.source_epoch): fact for fact in facts if fact.family == "control"
            }
            unsupported_families = [
                {"family": family, "reason": "canonical_projector_unavailable"}
                for family in sorted({fact.family for fact in facts if fact.family != "control"})
            ]
            # A heartbeat already bounds its facts to MAX_REDUCER_FACTS. Read
            # their heads and legacy leases set-wise instead of holding the
            # single writer through two SELECTs per control candidate.
            heads = {}
            if candidates:
                heads = {
                    (row["family"], row["subject_key"], row["source"], row["source_epoch"]): row
                    for row in connection.execute(
                        select(FactHead.__table__).where(
                            FactHead.family == "control",
                            tuple_(FactHead.subject_key, FactHead.source, FactHead.source_epoch).in_([key[1:] for key in candidates]),
                        )
                    ).mappings()
                }
            shadow_values = {}
            legacy_keys = set()
            for key, head in heads.items():
                value = json.loads(str(head["value_json"]))
                if not isinstance(value, dict):
                    raise ValueError("shadow fact head value must be an object")
                shadow_values[key] = value
                legacy_keys.add((str(value.get("session_id") or ""), str(value.get("provider") or "").strip().lower()))
            legacy_rows = {}
            if legacy_keys:
                for row in connection.execute(
                    select(LiveControlLease.__table__).where(
                        LiveControlLease.device_id == str(heartbeat["device_id"]).strip(),
                        tuple_(LiveControlLease.session_id, LiveControlLease.provider).in_(legacy_keys),
                    )
                ).mappings():
                    legacy_rows.setdefault((row["session_id"], row["provider"]), row)
            compared_axes = deltas = missing_heads = 0
            for fact in (candidates[key] for key in sorted(candidates)):
                key = (fact.family, fact.subject_key, fact.source, fact.source_epoch)
                head = heads.get(key)
                if head is None:
                    missing_heads += 1
                    continue
                shadow_value = shadow_values[key]
                session_id = str(shadow_value.get("session_id") or "")
                provider = str(shadow_value.get("provider") or "").strip().lower()
                legacy = legacy_rows.get((session_id, provider))
                if legacy is None:
                    compared_axes += 1
                    deltas += _record_shadow_parity_delta(
                        connection,
                        fact=fact,
                        head_hash=str(head["evidence_hash"]),
                        axis="managed_lease",
                        legacy_value=None,
                        reason="legacy_missing",
                        received_at=received_at,
                        commit_seq=commit_seq,
                    )
                    continue
                legacy_payload = json.loads(str(legacy["payload_json"] or "{}"))
                if not isinstance(legacy_payload, dict):
                    raise ValueError("legacy control lease payload must be an object")
                axes = (
                    ("state", legacy["state"], "state"),
                    ("bridge_status", legacy_payload.get("bridge_status"), "bridge_status"),
                    (
                        "thread_subscription_status",
                        legacy_payload.get("thread_subscription_status"),
                        "thread_subscription_status",
                    ),
                )
                for legacy_axis, legacy_value, shadow_axis in axes:
                    compared_axes += 1
                    legacy_value = _normalized_parity_axis(legacy_axis, legacy_value)
                    shadow_axis_value = _normalized_parity_axis(legacy_axis, shadow_value.get(shadow_axis))
                    if legacy_value == shadow_axis_value:
                        continue
                    deltas += _record_shadow_parity_delta(
                        connection,
                        fact=fact,
                        head_hash=str(head["evidence_hash"]),
                        axis=legacy_axis,
                        legacy_value=legacy_value,
                        reason="value_mismatch",
                        received_at=received_at,
                        commit_seq=commit_seq,
                    )
            if deltas:
                if known_delta_count is None:
                    known_delta_count = int(connection.execute(select(func.count()).select_from(FactParityDelta.__table__)).scalar_one())
                else:
                    known_delta_count += deltas
                if known_delta_count > _MAX_PARITY_DELTAS:
                    known_delta_count = _prune_shadow_parity_deltas(connection, known_delta_count=known_delta_count)
            return (
                {
                    "status": "compared",
                    "compared_axes": compared_axes,
                    "deltas": deltas,
                    "missing_heads": missing_heads,
                    "unsupported_families": unsupported_families,
                },
                known_delta_count,
            )
    except DBAPIError as exc:
        if exc.connection_invalidated or connection.invalidated:
            raise
        return {"status": "failed", "reason": "database_error"}, original_delta_count
    except SQLAlchemyError:
        if connection.invalidated:
            raise
        return {"status": "failed", "reason": "database_error"}, original_delta_count
    except (RecursionError, TypeError, ValueError):
        return {"status": "failed", "reason": "invalid_evidence"}, original_delta_count


def _shadow_facts_from_heartbeat(
    *,
    machine_evidence: dict[str, Any] | None,
):
    """Facts for this heartbeat's schema-v3 evidence, or why there are none.

    Evidence arrives as its own argument. It used to ride the stamp's
    ``raw_json``, which is a size-capped forensic copy of the payload, so a
    machine whose evidence grew past the cap had every heartbeat refused --
    liveness died with the evidence it carried.
    """

    evidence = machine_evidence
    if not isinstance(evidence, dict):
        return "no_evidence", []
    # The Runtime Host drops oversize evidence before it reaches the wire; this
    # repeats the bound for anyone calling the RPC directly, and reports it as
    # evidence state rather than refusing the heartbeat.
    if machine_evidence_bytes(evidence) > MAX_MACHINE_EVIDENCE_BYTES:
        return "oversize_evidence", []
    if evidence.get("schema_version") != 3:
        return "unsupported_schema", []
    facts = reducer_facts_from_machine_evidence(evidence)
    if len(facts) > MAX_REDUCER_FACTS:
        raise ValueError(f"shadow reducer batch exceeds {MAX_REDUCER_FACTS} facts")
    return "ready", facts


def _record_shadow_parity_delta(
    connection,
    *,
    fact,
    head_hash: str,
    axis: str,
    legacy_value: object,
    reason: str,
    received_at: datetime,
    commit_seq: int,
) -> int:
    legacy_fingerprint = hashlib.sha256(
        json.dumps(
            {"axis": axis, "value": legacy_value},
            sort_keys=True,
            separators=(",", ":"),
            default=str,
        ).encode()
    ).hexdigest()
    delta_key = hashlib.sha256(
        "\0".join(
            (
                fact.family,
                fact.subject_key,
                fact.source,
                fact.source_epoch,
                axis,
                reason,
                legacy_fingerprint,
                head_hash,
            )
        ).encode()
    ).hexdigest()
    table = FactParityDelta.__table__
    inserted = connection.execute(
        sqlite_insert(table)
        .values(
            delta_key=delta_key,
            family=fact.family,
            subject_key=fact.subject_key,
            source=fact.source,
            source_epoch=fact.source_epoch,
            axis=axis,
            reason=reason,
            legacy_fingerprint=legacy_fingerprint,
            shadow_head_hash=head_hash,
            detected_at=received_at,
            commit_seq=commit_seq,
        )
        .on_conflict_do_nothing(index_elements=[table.c.delta_key])
        .returning(table.c.delta_key)
    ).scalar_one_or_none()
    return 1 if inserted is not None else 0


def _prune_shadow_parity_deltas(connection, *, known_delta_count: int) -> int:
    table = FactParityDelta.__table__
    if known_delta_count <= _MAX_PARITY_DELTAS:
        return known_delta_count
    keep = select(table.c.delta_key).order_by(table.c.commit_seq.desc(), table.c.delta_key).limit(_MAX_PARITY_DELTAS)
    connection.execute(delete(table).where(table.c.delta_key.not_in(keep)))
    return _MAX_PARITY_DELTAS


def _normalized_parity_axis(axis: str, value: object) -> str | None:
    if value is None:
        return None
    normalized = str(value).strip()
    if not normalized:
        return None
    return normalized.lower() if axis == "state" else normalized


class _StageTimer:
    """Attribute a slow write to a stage rather than to the whole function.

    Deliberately dumb: a dict of elapsed milliseconds and one log line. It exists
    because the alternative was reasoning about which of six plausible stages
    costs a second, and reasoning is what produced two wrong hypotheses before
    this one.
    """

    __slots__ = ("_dimensions", "_label", "_last", "_stages", "_started")

    def __init__(self, label: str) -> None:
        self._label = label
        self._stages: dict[str, float] = {}
        self._started = time.perf_counter()
        self._last = self._started
        self._dimensions: dict[str, int | str] = {}

    def annotate(self, **dimensions: int | str) -> None:
        self._dimensions.update(dimensions)

    def mark(self, name: str) -> None:
        """Close the stage that ends here.

        A mark rather than a wrapping block: the stages are long multi-line
        statements, and re-indenting them to instrument them would make the diff
        about formatting instead of about measurement.
        """

        now = time.perf_counter()
        self._stages[name] = self._stages.get(name, 0.0) + (now - self._last) * 1000.0
        self._last = now

    def log_if_slow(self) -> None:
        total_ms = (time.perf_counter() - self._started) * 1000.0
        if total_ms < _STAGE_TIMER_SLOW_MS:
            return
        # Unmeasured time is the transaction's own commit plus anything not
        # wrapped. That is a real answer, so name it rather than let it hide in
        # the gap between the stages and the total.
        measured = sum(self._stages.values())
        breakdown = " ".join(f"{name}={value:.0f}ms" for name, value in sorted(self._stages.items(), key=lambda item: -item[1]))
        dimensions = " ".join(f"{name}={value}" for name, value in sorted(self._dimensions.items()))
        logging.getLogger(__name__).warning(
            "%s took %.0fms: %s unmeasured=%.0fms %s",
            self._label,
            total_ms,
            breakdown,
            max(0.0, total_ms - measured),
            dimensions,
        )


@contextmanager
def _write_transaction(engine: Engine, *, timer: _StageTimer | None = None):
    """Acquire SQLite's write reservation before mutation read-checks."""

    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        if timer is not None:
            timer.mark("begin")
        try:
            yield connection
            connection.commit()
            if timer is not None:
                timer.mark("commit")
        except BaseException:
            connection.rollback()
            raise
        finally:
            if timer is not None:
                timer.log_if_slow()


def _as_aware_utc(value: datetime | None) -> datetime | None:
    if value is None:
        return None
    if value.tzinfo is None:
        return value.replace(tzinfo=UTC)
    return value.astimezone(UTC)


def _encode_datetime(value: datetime | None) -> str | None:
    normalized = _as_aware_utc(value)
    return normalized.isoformat() if normalized is not None else None


# A repair statement names at most this many sessions, well under SQLite's
# bound-parameter limit, so a whole-corpus backfill (a bumped embedding
# identity) still runs as primary-key probes instead of one oversized IN.
_PROJECTOR_REPAIR_BATCH = 500
# Sessions per read snapshot in the render-staleness scan.
_PROJECTOR_SCAN_CHUNK = 2000


@dataclass(frozen=True)
class ProjectorRepairPlan:
    """Sessions a read-snapshot scan found needing projector-ledger repair."""

    eligible_sessions: int
    irrelevant_semantic: tuple[str, ...]
    missing_semantic: tuple[str, ...]
    missing_search: tuple[str, ...]
    missing_embeddings: tuple[str, ...]
    stale_render: tuple[str, ...]
    misaligned_embeddings: tuple[str, ...]
    retired: tuple[str, ...]

    def is_empty(self) -> bool:
        return not (
            self.irrelevant_semantic
            or self.missing_semantic
            or self.missing_search
            or self.missing_embeddings
            or self.stale_render
            or self.misaligned_embeddings
            or self.retired
        )


def _projector_repair_predicates() -> SimpleNamespace:
    """The predicates shared by the repair scan and the write that re-checks it."""

    sessions = StorageSession.__table__
    states = ProjectorState.__table__
    tombstones = LiveSessionTombstone.__table__
    eligible = (
        ~select(tombstones.c.session_id).where(tombstones.c.session_id == sessions.c.session_id).exists(),
        sessions.c.current_render_generation.is_not(None),
        sessions.c.render_state == "ready",
    )
    # search-v2 reads render objects frozen at its claimed revision. A
    # re-render that committed a newer current generation without raising
    # this target left the snapshot empty: the projector published zero
    # objects and recorded the session complete. On the 2026-09-24 owner
    # catalog 15,442 of 40,222 sessions were behind their generation, served
    # only from a search.db built before the re-render, and a rebuild dropped
    # them silently. Raise the target to the newest revision of the session's
    # current render; embeddings follow via the alignment below.
    # The render objects themselves were rewritten too, past both the session
    # and generation revisions, so the target is the newest of the three: the
    # first fix (session revision) still froze one 2,373-object session at 168
    # visible objects.
    render_objects = RenderObject.__table__
    current_generation_revision = func.max(
        sessions.c.commit_seq,
        func.coalesce(
            select(RenderGeneration.__table__.c.commit_seq)
            .where(RenderGeneration.__table__.c.generation_id == sessions.c.current_render_generation)
            .scalar_subquery(),
            0,
        ),
        func.coalesce(
            select(func.max(render_objects.c.commit_seq))
            .where(render_objects.c.generation_id == sessions.c.current_render_generation)
            .scalar_subquery(),
            0,
        ),
    )
    session_revision = (
        select(current_generation_revision)
        .where(
            sessions.c.session_id == states.c.session_id,
            *eligible,
            current_generation_revision > states.c.desired_revision,
        )
        .scalar_subquery()
    )
    search_alignment = states.alias("search_alignment")
    search_revision = (
        select(search_alignment.c.desired_revision)
        .where(
            search_alignment.c.projector == "search-v2",
            search_alignment.c.session_id == states.c.session_id,
        )
        .scalar_subquery()
    )
    retired_revision = (
        select(sessions.c.commit_seq)
        .where(sessions.c.session_id == states.c.session_id, sessions.c.render_state == "retired")
        .scalar_subquery()
    )
    search_rows = states.alias("embedding_seed_search")
    return SimpleNamespace(
        sessions=sessions,
        states=states,
        search_rows=search_rows,
        eligible=eligible,
        irrelevant_semantic=(
            states.c.projector == SEMANTIC_PROJECTOR_ID,
            states.c.session_id.in_(select(sessions.c.session_id).where(func.lower(sessions.c.provider) != "claude")),
        ),
        semantic_candidates=(
            *eligible,
            func.lower(sessions.c.provider) == "claude",
            sessions.c.semantic_projection_version < 1,
        ),
        embedding_seed=(search_rows.c.projector == "search-v2",),
        session_revision=session_revision,
        stale_render=(states.c.projector == "search-v2", session_revision.is_not(None)),
        # The same rows as ``stale_render``, as a join that computes the
        # revision once per session. The scalar subquery above evaluates it
        # for the column and again for its WHERE; the scan uses this form and
        # the write keeps the subquery because it needs the value.
        stale_render_scan=(
            states.c.projector == "search-v2",
            states.c.session_id == sessions.c.session_id,
            *eligible,
            current_generation_revision > states.c.desired_revision,
        ),
        search_revision=search_revision,
        alignment=(
            states.c.projector == EMBEDDING_PROJECTOR_ID,
            search_revision.is_not(None),
            states.c.desired_revision != search_revision,
        ),
        retired_revision=retired_revision,
        retired=(
            states.c.projector.in_(KNOWN_PROJECTORS),
            retired_revision.is_not(None),
            states.c.desired_revision < retired_revision,
        ),
    )


__all__ = ["CatalogStore", "DEVICE_TOKEN_LIMIT_PER_OWNER"]


# Every commit with a native id reads the newest delegation.spawn facts in its
# owner/machine/provider scope. Walk ix_session_provider_facts_kind_at newest
# first and check each fact's scope by primary key, so the read stops at the
# limit. As a join the planner started from every session of the provider and
# sorted all their spawn facts (22.7 ms for claude on david010 with 290 spawn
# facts, ~300 ms with ~100k); the index's trailing columns are the full ORDER BY.
_NEWEST_SCOPED_SPAWN_FACTS = text(
    """
    SELECT f.payload_json, f.source_position, f.at, f.session_id
    FROM session_provider_facts AS f INDEXED BY ix_session_provider_facts_kind_at
    WHERE f.kind = 'delegation.spawn'
      AND f.session_id != :session_id
      AND EXISTS (
        SELECT 1 FROM sessions AS s
        WHERE s.session_id = f.session_id
          AND s.owner_id = :owner_id AND s.machine_id = :machine_id AND s.provider = :provider
      )
    ORDER BY f.at DESC, f.source_position DESC, f.id DESC
    LIMIT :limit
    """
)

_ORPHAN_SCOPE = """
      AND provider = :provider AND owner_id = :owner_id AND machine_id = :machine_id
      AND subagent_parent_session_id IS NULL AND session_id != :session_key
"""

_ORPHANS_BY_PARENT_SOURCE = text(
    "SELECT session_id, subagent_parent_provider_session_id, subagent_parent_source_id "
    "FROM sessions INDEXED BY ix_sessions_subagent_parent_source_id "
    "WHERE subagent_parent_source_id = :parent_source_id" + _ORPHAN_SCOPE
)

_ORPHANS_BY_PARENT_NATIVE_ID = text(
    "SELECT session_id, subagent_parent_provider_session_id, subagent_parent_source_id "
    "FROM sessions INDEXED BY ix_sessions_subagent_parent_provider_session_id "
    "WHERE subagent_parent_provider_session_id IN :alias_values "
    "AND subagent_parent_source_id IS NULL" + _ORPHAN_SCOPE
).bindparams(bindparam("alias_values", expanding=True))


# Every claim poll looks its token up. The production catalog's planner
# statistics predate most of its rows and say all 196 rows share one
# claim_token value, so SQLite scanned the projector (28 ms on the frozen
# owner catalog) instead of probing this index (0.01 ms). A capped ANALYZE
# misjudges it the same way; INDEXED BY holds whatever the statistics say.
_PROJECTOR_ROWS_BY_CLAIM_TOKEN = text(
    f"""
    SELECT {", ".join(column.name for column in ProjectorState.__table__.c)}
    FROM projector_state INDEXED BY ix_projector_state_claim_token
    WHERE claim_token = :claim_token AND projector = :projector
    ORDER BY session_id
    """
).columns(*ProjectorState.__table__.c)


# The same eligibility as claim_projector_lag's predicates for search-v2 (no
# tombstone filter for that projector). CROSS JOIN pins sessions as the outer
# loop, so SQLite walks ix_sessions_last_activity_at instead of sorting. The
# select list is named, not p.*: .columns() maps by position, and a long-lived
# database's physical column order differs from the model's once startup has
# auto-added columns.
_PROJECTOR_STATE_SELECT_LIST = ", ".join(f"p.{column.name}" for column in ProjectorState.__table__.c)
_SEARCH_CLAIM_NEWEST_FIRST_WALK = (
    text(
        f"""
        SELECT {_PROJECTOR_STATE_SELECT_LIST}, s.last_activity_at AS walk_activity_at
        FROM sessions AS s CROSS JOIN projector_state AS p
          ON p.projector = 'search-v2' AND p.session_id = s.session_id
        WHERE p.desired_revision > p.completed_revision
          AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= :now)
          AND (p.retry_at IS NULL OR p.retry_at <= :now)
          AND (:floor IS NULL OR s.last_activity_at <= :floor)
        ORDER BY s.last_activity_at DESC
        LIMIT :row_limit
        """
    )
    .bindparams(bindparam("now", type_=DateTime()), bindparam("floor", type_=DateTime()))
    .columns(*ProjectorState.__table__.c, column("walk_activity_at", DateTime()))
)


# The mixins import this module's helpers, so they load after them.
from zerg.catalogd.store_mixins.accounts import AccountsMixin  # noqa: E402
from zerg.catalogd.store_mixins.ingest import IngestMixin  # noqa: E402
from zerg.catalogd.store_mixins.inputs import InputsMixin  # noqa: E402
from zerg.catalogd.store_mixins.interactions import InteractionsMixin  # noqa: E402
from zerg.catalogd.store_mixins.launch import LaunchMixin  # noqa: E402
from zerg.catalogd.store_mixins.legacy import LegacyMigrationMixin  # noqa: E402
from zerg.catalogd.store_mixins.machines import MachinesMixin  # noqa: E402
from zerg.catalogd.store_mixins.projectors import ProjectorsMixin  # noqa: E402
from zerg.catalogd.store_mixins.render_shadow import RenderShadowMixin  # noqa: E402
from zerg.catalogd.store_mixins.sessions import SessionsMixin  # noqa: E402
from zerg.catalogd.store_mixins.storage import StorageMixin  # noqa: E402


class CatalogStore(
    AccountsMixin,
    MachinesMixin,
    InteractionsMixin,
    LaunchMixin,
    InputsMixin,
    SessionsMixin,
    IngestMixin,
    StorageMixin,
    ProjectorsMixin,
    RenderShadowMixin,
    LegacyMigrationMixin,
):
    """Small product operations over the bounded catalog.

    Methods are deliberately synchronous: the daemon invokes mutations on one
    executor and explicitly read-only operations on a separate bounded pool,
    keeping SQLite work off the asyncio socket loop while WAL readers remain
    available during background writes.
    """

    def reset_e2e_user_data(self) -> dict[str, object]:
        """Clear browser-test product state while retaining its authority.

        Catalogd remains the only SQLite owner.  The E2E Runtime Host keeps the
        dev user and device tokens created by Playwright;
        every session/fact/interaction row is removed between tests.
        """

        if os.getenv("ENVIRONMENT", "").strip() != "test:e2e" or os.getenv("TESTING", "").strip().lower() not in _TRUTHY_ENV:
            raise ValueError("E2E catalog reset is available only in test:e2e")
        metadata = MetaData()
        metadata.reflect(bind=self.engine)
        preserved = {"catalog_meta", "users", "device_tokens"}
        cleared: list[str] = []
        with self.engine.connect() as connection:
            connection.exec_driver_sql("PRAGMA foreign_keys=OFF")
            try:
                for table in reversed(metadata.sorted_tables):
                    if table.name in preserved:
                        continue
                    connection.execute(table.delete())
                    cleared.append(table.name)
                connection.commit()
            finally:
                connection.exec_driver_sql("PRAGMA foreign_keys=ON")
        from zerg.catalogd.schema import initialize_catalog_schema

        initialize_catalog_schema(self.engine)
        self._shadow_parity_delta_count = None
        return {"reset": True, "tables_cleared": sorted(cleared)}

    def retire_archive_outbox(self) -> dict[str, int | str]:
        """Remove dead monolith projections and retain launch rows only as completed receipts."""

        table = LiveArchiveOutbox.__table__
        observed_at = datetime.now(UTC)
        obsolete_kinds = ("heartbeat_stamp.v1", "runtime_event.v1", "session_input_receipt.v1")
        launch_kinds = ("managed_local_launch.v1",)
        with _write_transaction(self.engine) as connection:
            deleted = connection.execute(delete(table).where(table.c.kind.in_(obsolete_kinds))).rowcount or 0
            completed = (
                connection.execute(
                    update(table)
                    .where(table.c.kind.in_(launch_kinds), table.c.drained_at.is_(None))
                    .values(drained_at=table.c.created_at, last_error=None)
                ).rowcount
                or 0
            )
            pruned = (
                connection.execute(
                    delete(table).where(
                        table.c.kind.in_(launch_kinds),
                        table.c.drained_at.isnot(None),
                        table.c.drained_at < observed_at - timedelta(days=30),
                    )
                ).rowcount
                or 0
            )
            commit_seq = _advance_commit_seq(connection, observed_at) if deleted or completed or pruned else _current_commit_seq(connection)
            return {
                "deleted": int(deleted),
                "completed": int(completed),
                "pruned": int(pruned),
                "commit_seq": str(commit_seq),
            }

    def __init__(self, engine: Engine) -> None:
        self.engine = engine
        self._shadow_parity_delta_count: int | None = None
        # Lower bound of heartbeat stamps that may still carry raw_json; None sweeps all.
        # Newest-first search claims resume their session walk below the
        # newest row the previous walk could claim; see SEARCH_CLAIM_WALK_RESTART.
        self._search_walk_floor: datetime | None = None
        self._search_walk_started = 0.0
        self._search_claim_turn = 0

    @staticmethod
    def _resolve_session_owner_id(connection: Any, *, session_id: str) -> str | None:
        """Resolve the durable owner binding for one session, or None when unbound."""

        live_owner = connection.execute(select(LiveSession.owner_id).where(LiveSession.session_id == session_id)).scalar_one_or_none()
        if live_owner is not None:
            return str(live_owner)
        storage_owner = connection.execute(
            select(StorageSession.owner_id).where(StorageSession.session_id == session_id)
        ).scalar_one_or_none()
        if storage_owner is not None:
            return str(storage_owner)

        # A Helm launch binds its owner on the attempt row before any transcript
        # ingest exists, so it is the only durable owner a freshly launched
        # managed session has. Ambiguous attempts bind nothing.
        launch_owners = {
            str(row.owner_id)
            for row in connection.execute(
                select(LiveSessionLaunchAttempt.owner_id).where(
                    LiveSessionLaunchAttempt.session_id == session_id,
                    LiveSessionLaunchAttempt.owner_id.is_not(None),
                )
            )
        }
        if len(launch_owners) == 1:
            return launch_owners.pop()

        catalog_origin = connection.execute(
            select(LiveSessionCatalog.origin_kind).where(LiveSessionCatalog.session_id == session_id)
        ).scalar_one_or_none()
        if catalog_origin != "console":
            return None
        outbox_owner = connection.execute(
            select(func.json_extract(LiveArchiveOutbox.payload_json, "$.session.owner_id")).where(
                LiveArchiveOutbox.idempotency_key == f"console_session_create.v1:{session_id}"
            )
        ).scalar_one_or_none()
        return str(outbox_owner) if outbox_owner is not None else None

    @staticmethod
    def _session_explicitly_belongs_to_owner(connection: Any, *, session_id: str, owner_id: int) -> bool:
        """Fail closed unless a durable row explicitly binds the session owner."""

        owner_exists = connection.execute(
            select(LiveUser.id).where(LiveUser.id == owner_id, LiveUser.is_active.is_(True))
        ).scalar_one_or_none()
        if owner_exists is None:
            return False
        return CatalogStore._resolve_session_owner_id(connection, session_id=session_id) == str(owner_id)

    def checkpoint_passive(self) -> dict[str, int]:
        """Run a non-blocking WAL checkpoint owned by catalogd."""

        with self.engine.connect() as connection:
            busy, log_frames, checkpointed_frames = connection.exec_driver_sql("PRAGMA wal_checkpoint(PASSIVE)").one()
        return {
            "busy": int(busy),
            "log_frames": int(log_frames),
            "checkpointed_frames": int(checkpointed_frames),
        }

    def checkpoint_truncate(self, *, busy_timeout_ms: int | None = None) -> dict[str, int]:
        """Reclaim the WAL file itself.

        PASSIVE checkpoints reuse WAL space but never shrink the file, so the
        on-disk WAL only ever records its own high-water mark -- 692 MB on the
        dogfood tenant, long after the burst that caused it. TRUNCATE is the only
        mode that gives the space back. It blocks, so callers run it when the
        writer is idle or on the writer's own turn with a short
        `busy_timeout_ms`, and treat `busy` as "try again later", never as an
        error.
        """

        with self.engine.connect() as connection:
            if busy_timeout_ms is None:
                busy, log_frames, checkpointed_frames = connection.exec_driver_sql("PRAGMA wal_checkpoint(TRUNCATE)").one()
            else:
                previous = connection.exec_driver_sql("PRAGMA busy_timeout").scalar()
                connection.exec_driver_sql(f"PRAGMA busy_timeout={int(busy_timeout_ms)}")
                try:
                    busy, log_frames, checkpointed_frames = connection.exec_driver_sql("PRAGMA wal_checkpoint(TRUNCATE)").one()
                finally:
                    connection.exec_driver_sql(f"PRAGMA busy_timeout={int(previous)}")
        return {
            "busy": int(busy),
            "log_frames": int(log_frames),
            "checkpointed_frames": int(checkpointed_frames),
        }
