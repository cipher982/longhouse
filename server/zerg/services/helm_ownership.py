"""Helm ownership predicates and latest-run ordering over the live store.

This is a leaf module: catalogd imports it, so it must not pull in
``zerg.database``, FastAPI or the heavier live-control services.
"""

from __future__ import annotations

from typing import Any

from sqlalchemy.orm import Session

from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun

CONTROL_ACQUISITION_KINDS = ("spawned_control", "adopted_control")
_INACTIVE_CONNECTION_STATES = frozenset({"released", "ended"})
CONSOLE_RUN_LAUNCH_ORIGIN = "console_turn"


def latest_run_order_by(run_columns: Any = LiveSessionRun) -> tuple[Any, ...]:
    """Canonical ordering for selecting the latest run on a thread.

    Newest ``started_at`` always wins so an ancient orphaned open run on a dead
    machine cannot outrank a newer run that started and ended after it. Within
    the same ``started_at`` timestamp tick, an open run (``ended_at IS NULL``)
    outranks already-ended runs so fast same-tick retries/continuations are not
    hidden by random UUID4 lexicographic order.
    """

    return (
        run_columns.started_at.desc(),
        run_columns.ended_at.is_(None).desc(),
        run_columns.ended_at.desc(),
        run_columns.id.desc(),
    )


def is_helm_run_origin(launch_origin: str | None) -> bool:
    """Whether a run's ``launch_origin`` represents Helm (non-Console) ownership.

    Every non-empty origin other than ``console_turn`` (``longhouse_spawned``,
    ``longhouse_continued``, ``external_adopted``) is Helm-owned. Empty or
    ``None`` returns False so a missing run never reads as Helm-owned.
    """

    normalized = str(launch_origin or "").strip()
    return bool(normalized) and normalized != CONSOLE_RUN_LAUNCH_ORIGIN


def is_active_helm_connection(
    *,
    released_at: object | None,
    acquisition_kind: str | None,
    state: str | None = None,
) -> bool:
    """Whether one connection row still represents active Helm control."""

    return (
        released_at is None
        and str(acquisition_kind or "") in CONTROL_ACQUISITION_KINDS
        and str(state or "").lower() not in _INACTIVE_CONNECTION_STATES
    )


def session_has_active_helm_ownership(
    *,
    latest_run_launch_origin: str | None,
    latest_run_ended_at: object | None,
    has_active_helm_connection: bool,
) -> bool:
    """Canonical predicate: does Helm currently own execution on this session?"""

    if has_active_helm_connection:
        return True
    return latest_run_ended_at is None and is_helm_run_origin(latest_run_launch_origin)


def thread_has_active_helm_ownership(db: Session, *, thread_id: str) -> bool:
    """Canonical DB check: does Helm hold an open run or live control connection on ``thread_id``?"""

    open_runs = (
        db.query(LiveSessionRun.id, LiveSessionRun.launch_origin)
        .filter(
            LiveSessionRun.thread_id == thread_id,
            LiveSessionRun.ended_at.is_(None),
        )
        .all()
    )
    if not open_runs:
        return False
    if any(
        session_has_active_helm_ownership(
            latest_run_launch_origin=row.launch_origin,
            latest_run_ended_at=None,
            has_active_helm_connection=False,
        )
        for row in open_runs
    ):
        return True
    open_run_ids = [str(row.id) for row in open_runs]
    open_connections = (
        db.query(
            LiveSessionConnection.released_at,
            LiveSessionConnection.acquisition_kind,
            LiveSessionConnection.state,
        )
        .filter(
            LiveSessionConnection.run_id.in_(open_run_ids),
            LiveSessionConnection.released_at.is_(None),
        )
        .all()
    )
    has_active_connection = any(
        is_active_helm_connection(
            released_at=conn.released_at,
            acquisition_kind=conn.acquisition_kind,
            state=conn.state,
        )
        for conn in open_connections
    )
    return session_has_active_helm_ownership(
        latest_run_launch_origin=None,
        latest_run_ended_at=None,
        has_active_helm_connection=has_active_connection,
    )
