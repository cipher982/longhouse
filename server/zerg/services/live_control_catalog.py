"""Hot session identity and capability projection for catalog-mode control."""

from __future__ import annotations

import asyncio
import logging
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import TYPE_CHECKING
from typing import Any
from typing import Literal
from typing import Mapping
from uuid import UUID
from uuid import uuid4

from sqlalchemy import select
from sqlalchemy.orm import Session

from zerg.catalogd.models import FactHead
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.provider_contract.managed_provider_contracts import contract_for_provider
from zerg.services.catalog_write_retry import finish_input_receipt
from zerg.services.managed_control_state import DEFAULT_MANAGED_CONTROL_LEASE_TTL_MS
from zerg.services.session_input_links import dispatched_event_id
from zerg.services.session_state_facts_projector import authorize_exact_control_fact
from zerg.utils.time import normalize_utc

if TYPE_CHECKING:  # pragma: no cover - typing only, avoids a runtime import cycle
    from zerg.services.managed_control_dispatcher import ManagedControlDispatchResult

logger = logging.getLogger(__name__)
_CONTROL_ACQUISITION_KINDS = ("spawned_control", "adopted_control")
_INACTIVE_CONNECTION_STATES = frozenset({"released", "ended"})
CONSOLE_RUN_LAUNCH_ORIGIN = "console_turn"
_CANONICAL_AUTH_PROVIDERS = frozenset({"codex", "claude", "opencode", "cursor", "antigravity", "pi", "omp"})
# The live-control capabilities this module can authorize, and the reducer
# operation each one requires. Anything else is refused as ``unsupported``.
# Turn-scoped Console commands (session.turn.start / session.turn.interrupt) are
# deliberately absent: they never reach this gate.
_CANONICAL_OPERATION_BY_CAPABILITY = {
    "send": "send_input",
    "interrupt": "interrupt",
    "terminate": "terminate",
}
_INPUT_RECOVERY_CATALOG_TIMEOUT_SECONDS = 5.0


def canonical_command_authorization_providers() -> tuple[str, ...]:
    """Return providers whose adapters can produce canonical control facts."""

    return tuple(sorted(_CANONICAL_AUTH_PROVIDERS))


def canonical_live_control_capabilities() -> tuple[str, ...]:
    """Return the capabilities ``get_canonical_live_control_grant`` can serve.

    Callers that need to know which advertised controls are subject to canonical
    authorization read this instead of hand-copying the set, which is how the
    two statements drift apart.
    """

    return tuple(sorted(_CANONICAL_OPERATION_BY_CAPABILITY))


@dataclass(frozen=True)
class LiveControlSession:
    """The bounded AgentSession shape required by machine-control dispatch."""

    id: UUID
    provider: str
    device_id: str | None
    device_name: str | None
    cwd: str | None
    project: str | None
    git_repo: str | None
    git_branch: str | None
    ended_at: object | None
    closed_at: object | None
    close_reason: str | None
    permission_mode: str
    primary_thread_id: UUID | None
    command_family: Literal["console_turn", "live_control"]
    catalog_facts: dict | None = None


@dataclass(frozen=True)
class LiveControlGrant:
    catalog_connection_id: int
    connection_id: str | int
    run_id: str
    lease_generation: str
    identity_source: Literal["adapter_bound", "legacy_synthetic"]
    last_health_at: datetime | None = None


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
        and str(acquisition_kind or "") in _CONTROL_ACQUISITION_KINDS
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


def _resolve_command_family(
    *,
    origin_kind: str | None,
    closed_at: object | None,
    latest_run_launch_origin: str | None,
    latest_run_ended_at: object | None,
    has_active_helm_connection: bool,
) -> Literal["console_turn", "live_control"]:
    """Route input to Console when in Console mode or continuing an ended managed Helm run."""

    normalized_origin = str(origin_kind or "").strip().lower()
    normalized_launch_origin = str(latest_run_launch_origin or "").strip()
    # An active Helm connection or an open Helm run owns live control even when
    # the conversation originally started in Console.
    if session_has_active_helm_ownership(
        latest_run_launch_origin=latest_run_launch_origin,
        latest_run_ended_at=latest_run_ended_at,
        has_active_helm_connection=has_active_helm_connection,
    ):
        return "live_control"
    if normalized_origin == "console":
        return "console_turn"
    if normalized_launch_origin == CONSOLE_RUN_LAUNCH_ORIGIN:
        return "console_turn"
    if closed_at is None and latest_run_ended_at is not None and normalized_launch_origin in {"longhouse_spawned", "longhouse_continued"}:
        return "console_turn"
    return "live_control"


def load_live_control_session(db: Session, session_id: UUID | str) -> LiveControlSession | None:
    key = str(session_id)
    row = db.query(LiveSessionCatalog).filter(LiveSessionCatalog.session_id == key).first()
    if row is None:
        return None
    try:
        parsed_id = UUID(str(row.session_id))
    except ValueError:
        return None
    thread_id = None
    if row.primary_thread_id:
        try:
            thread_id = UUID(str(row.primary_thread_id))
        except ValueError:
            thread_id = None
    latest_run = None
    has_active_helm_connection = False
    if row.primary_thread_id:
        latest_run = (
            db.query(LiveSessionRun).filter(LiveSessionRun.thread_id == str(row.primary_thread_id)).order_by(*latest_run_order_by()).first()
        )
        if latest_run is not None and latest_run.ended_at is None:
            connections = (
                db.query(
                    LiveSessionConnection.released_at,
                    LiveSessionConnection.acquisition_kind,
                    LiveSessionConnection.state,
                )
                .filter(
                    LiveSessionConnection.run_id == str(latest_run.id),
                    LiveSessionConnection.released_at.is_(None),
                )
                .all()
            )
            has_active_helm_connection = any(
                is_active_helm_connection(
                    released_at=conn.released_at,
                    acquisition_kind=conn.acquisition_kind,
                    state=conn.state,
                )
                for conn in connections
            )
    command_family = _resolve_command_family(
        origin_kind=row.origin_kind,
        closed_at=row.closed_at,
        latest_run_launch_origin=latest_run.launch_origin if latest_run is not None else None,
        latest_run_ended_at=latest_run.ended_at if latest_run is not None else None,
        has_active_helm_connection=has_active_helm_connection,
    )
    return LiveControlSession(
        id=parsed_id,
        provider=str(row.provider or "unknown"),
        device_id=str(row.device_id).strip() if row.device_id else None,
        device_name=str(row.device_name).strip() if row.device_name else None,
        cwd=row.cwd,
        project=row.project,
        git_repo=row.git_repo,
        git_branch=row.git_branch,
        ended_at=row.ended_at,
        closed_at=row.closed_at,
        close_reason=str(row.close_reason).strip() if row.close_reason else None,
        command_family=command_family,
        permission_mode=str(row.permission_mode or "bypass"),
        primary_thread_id=thread_id,
    )


def load_live_control_session_snapshot(session_id: UUID | str, *, owner_id: int) -> LiveControlSession | None:
    """Load bounded control facts through catalogd without opening SQLite."""

    from zerg.services.catalog_read_gateway import CatalogReadError
    from zerg.services.catalog_read_gateway import session_snapshot

    try:
        result = session_snapshot(str(session_id), owner_id=owner_id)
    except CatalogReadError:
        # Do not answer "no such session" when the catalog could not answer at
        # all. None here reaches callers that raise 404, so a timed-out or
        # unavailable catalog was being reported to the user as a session that
        # does not exist -- evidence we failed to read becoming a fact we
        # invented. Unknown stays unknown and surfaces as unavailable.
        logger.warning("Catalog control snapshot failed for session %s", session_id, exc_info=True)
        raise
    facts = result.get("facts")
    if result.get("found") is not True or not isinstance(facts, dict):
        return None
    catalog = facts.get("catalog")
    if not isinstance(catalog, dict):
        return None

    def _datetime(value):
        return normalize_utc(datetime.fromisoformat(value)) if isinstance(value, str) and value else None

    primary_thread_id = catalog.get("primary_thread_id")
    latest_run = facts.get("latest_run") if isinstance(facts.get("latest_run"), dict) else None
    connections = facts.get("connections") if isinstance(facts.get("connections"), list) else []
    has_active_helm_connection = any(
        isinstance(conn, dict)
        and is_active_helm_connection(
            released_at=conn.get("released_at"),
            acquisition_kind=conn.get("acquisition_kind"),
            state=conn.get("state"),
        )
        for conn in connections
    )
    command_family = _resolve_command_family(
        origin_kind=catalog.get("origin_kind"),
        closed_at=_datetime(catalog.get("closed_at")),
        latest_run_launch_origin=latest_run.get("launch_origin") if latest_run is not None else None,
        latest_run_ended_at=_datetime(latest_run.get("ended_at")) if latest_run is not None else None,
        has_active_helm_connection=has_active_helm_connection,
    )
    return LiveControlSession(
        id=UUID(str(catalog["session_id"])),
        provider=str(catalog.get("provider") or "unknown"),
        device_id=str(catalog["device_id"]) if catalog.get("device_id") else None,
        device_name=str(catalog["device_name"]) if catalog.get("device_name") else None,
        cwd=catalog.get("cwd"),
        project=catalog.get("project"),
        git_repo=catalog.get("git_repo"),
        git_branch=catalog.get("git_branch"),
        ended_at=_datetime(catalog.get("ended_at")),
        closed_at=_datetime(catalog.get("closed_at")),
        close_reason=str(catalog["close_reason"]) if catalog.get("close_reason") else None,
        command_family=command_family,
        permission_mode=str(catalog.get("permission_mode") or "bypass"),
        primary_thread_id=UUID(str(primary_thread_id)) if primary_thread_id else None,
        catalog_facts=facts,
    )


def get_live_control_grant(
    db: Session,
    *,
    session_id: UUID | str,
    capability: str,
    now: datetime | None = None,
) -> LiveControlGrant | None:
    """Return the exact grant on the primary latest open run, or fail closed."""

    column = {
        "send": LiveSessionConnection.can_send_input,
        "interrupt": LiveSessionConnection.can_interrupt,
        "terminate": LiveSessionConnection.can_terminate,
    }.get(capability)
    if column is None:
        raise ValueError(f"unknown live control capability: {capability}")
    observed_at = normalize_utc(now) or datetime.now(timezone.utc)
    freshness_cutoff = observed_at - timedelta(milliseconds=DEFAULT_MANAGED_CONTROL_LEASE_TTL_MS)
    latest_open_run = (
        db.query(LiveSessionRun.id)
        .join(LiveSessionThread, LiveSessionThread.id == LiveSessionRun.thread_id)
        .filter(
            LiveSessionThread.session_id == str(session_id),
            LiveSessionThread.is_primary == 1,
            LiveSessionRun.ended_at.is_(None),
        )
        .order_by(LiveSessionRun.started_at.desc(), LiveSessionRun.id.desc())
        .limit(1)
        .scalar_subquery()
    )
    row = (
        db.query(
            LiveSessionConnection.id,
            LiveSessionConnection.run_id,
            LiveSessionConnection.adapter_connection_id,
            LiveSessionConnection.lease_generation,
            LiveSessionConnection.acquired_at,
        )
        .join(LiveSessionRun, LiveSessionRun.id == LiveSessionConnection.run_id)
        .join(LiveSessionThread, LiveSessionThread.id == LiveSessionRun.thread_id)
        .filter(
            LiveSessionThread.session_id == str(session_id),
            LiveSessionThread.is_primary == 1,
            LiveSessionRun.id == latest_open_run,
            LiveSessionRun.ended_at.is_(None),
            LiveSessionConnection.acquisition_kind.in_(_CONTROL_ACQUISITION_KINDS),
            LiveSessionConnection.state == "attached",
            LiveSessionConnection.released_at.is_(None),
            LiveSessionConnection.last_health_at.is_not(None),
            LiveSessionConnection.last_health_at > freshness_cutoff,
            column == 1,
        )
        .order_by(
            LiveSessionConnection.adapter_connection_id.is_not(None).desc(),
            LiveSessionConnection.last_health_at.desc(),
            LiveSessionConnection.id.desc(),
        )
        .limit(1)
        .first()
    )
    if row is None:
        return None
    adapter_connection_id = str(row.adapter_connection_id or "").strip()
    adapter_generation = str(row.lease_generation or "").strip()
    if bool(adapter_connection_id) != bool(adapter_generation):
        return None
    if adapter_connection_id and adapter_generation:
        return LiveControlGrant(
            catalog_connection_id=int(row.id),
            connection_id=adapter_connection_id,
            run_id=str(row.run_id),
            lease_generation=adapter_generation,
            identity_source="adapter_bound",
        )

    acquired_at = normalize_utc(row.acquired_at)
    generation = f"{row.id}:{acquired_at.isoformat()}" if acquired_at is not None else str(row.id)
    return LiveControlGrant(
        catalog_connection_id=int(row.id),
        connection_id=int(row.id),
        run_id=str(row.run_id),
        lease_generation=generation,
        identity_source="legacy_synthetic",
    )


def get_bound_live_control_identity(
    db: Session,
    *,
    session_id: UUID | str,
) -> LiveControlGrant | None:
    """Resolve the current catalog binding without consulting legacy grants."""

    latest_open_run = (
        db.query(LiveSessionRun.id)
        .join(LiveSessionThread, LiveSessionThread.id == LiveSessionRun.thread_id)
        .filter(
            LiveSessionThread.session_id == str(session_id),
            LiveSessionThread.is_primary == 1,
            LiveSessionRun.ended_at.is_(None),
        )
        .order_by(LiveSessionRun.started_at.desc(), LiveSessionRun.id.desc())
        .limit(1)
        .scalar_subquery()
    )
    row = (
        db.query(
            LiveSessionConnection.id,
            LiveSessionConnection.run_id,
            LiveSessionConnection.adapter_connection_id,
            LiveSessionConnection.lease_generation,
            LiveSessionConnection.last_health_at,
        )
        .join(LiveSessionRun, LiveSessionRun.id == LiveSessionConnection.run_id)
        .join(LiveSessionThread, LiveSessionThread.id == LiveSessionRun.thread_id)
        .filter(
            LiveSessionThread.session_id == str(session_id),
            LiveSessionThread.is_primary == 1,
            LiveSessionRun.id == latest_open_run,
            LiveSessionRun.ended_at.is_(None),
            LiveSessionConnection.acquisition_kind.in_(_CONTROL_ACQUISITION_KINDS),
            LiveSessionConnection.state == "attached",
            LiveSessionConnection.released_at.is_(None),
            LiveSessionConnection.adapter_connection_id.is_not(None),
            LiveSessionConnection.lease_generation.is_not(None),
        )
        .order_by(LiveSessionConnection.last_health_at.desc(), LiveSessionConnection.id.desc())
        .limit(1)
        .first()
    )
    if row is None:
        return None
    connection_id = str(row.adapter_connection_id or "").strip()
    generation = str(row.lease_generation or "").strip()
    if not connection_id or not generation:
        return None
    return LiveControlGrant(
        catalog_connection_id=int(row.id),
        connection_id=connection_id,
        run_id=str(row.run_id),
        lease_generation=generation,
        identity_source="adapter_bound",
        last_health_at=normalize_utc(row.last_health_at),
    )


def live_control_command_block_reason(db: Session, *, session_id: UUID | str) -> str | None:
    """Revalidate disposition and the latest run before any control grant.

    This gate is shared by legacy and canonical authorization. Session-level
    ``ended_at`` is deliberately ignored: it is reversible archive/launch
    metadata, not explicit disposition.
    """

    session = db.query(LiveSessionCatalog.closed_at).filter(LiveSessionCatalog.session_id == str(session_id)).first()
    if session is None:
        return "control_unavailable"
    if normalize_utc(session.closed_at) is not None:
        return "session_closed"
    latest_run = (
        db.query(LiveSessionRun.ended_at)
        .join(LiveSessionThread, LiveSessionThread.id == LiveSessionRun.thread_id)
        .filter(
            LiveSessionThread.session_id == str(session_id),
            LiveSessionThread.is_primary == 1,
        )
        .order_by(*latest_run_order_by())
        .first()
    )
    if latest_run is not None and normalize_utc(latest_run.ended_at) is not None:
        return "run_ended"
    return None


def get_canonical_live_control_grant(
    db: Session,
    *,
    session_id: UUID | str,
    provider: str,
    device_id: str,
    capability: str,
    now: datetime,
) -> tuple[LiveControlGrant | None, str | None]:
    """Require exact agreement between the catalog lease and reducer evidence."""

    operation = _CANONICAL_OPERATION_BY_CAPABILITY.get(capability)
    if operation is None:
        return None, "unsupported"
    normalized_provider = str(provider or "").strip().lower()
    if normalized_provider not in _CANONICAL_AUTH_PROVIDERS:
        return None, "unsupported"
    contract = contract_for_provider(normalized_provider)
    if contract is None or not bool(getattr(contract, operation, False)):
        return None, "unsupported"
    block_reason = live_control_command_block_reason(db, session_id=session_id)
    if block_reason is not None:
        return None, block_reason
    session = db.query(LiveSessionCatalog).filter(LiveSessionCatalog.session_id == str(session_id)).one_or_none()
    if session is None:  # Defensive: the shared transaction-time gate already checked this.
        return None, "control_unavailable"
    if str(session.provider or "").strip().lower() != normalized_provider:
        return None, "identity_diverged"
    if device_id and str(session.device_id or "").strip() != str(device_id).strip():
        return None, "identity_diverged"
    grant = get_bound_live_control_identity(db, session_id=session_id)
    if grant is None:
        return None, "identity_unbound"
    connection_id = str(grant.connection_id)
    subject_key = f"connection:{connection_id}:{grant.lease_generation}"
    heads = [
        dict(row)
        for row in db.execute(
            select(FactHead.__table__)
            .where(FactHead.family == "control", FactHead.subject_key == subject_key)
            .order_by(FactHead.source, FactHead.source_epoch)
        ).mappings()
    ]
    supported_operations = {
        name
        for name in ("send_input", "interrupt", "terminate", "tail_output", "resume")
        if bool(getattr(contract, "can_resume" if name == "resume" else name, False))
    }
    authorization = authorize_exact_control_fact(
        session_id=str(session_id),
        run_id=grant.run_id,
        provider=normalized_provider,
        connection_id=connection_id,
        lease_generation=grant.lease_generation,
        operation=operation,
        heads=heads,
        supported_operations=supported_operations,
        now=now,
        asserted_at=grant.last_health_at,
    )
    if not authorization.allowed:
        return None, authorization.reason or "control_unavailable"
    return grant, None


def live_control_capability_available(
    db: Session,
    *,
    session_id: UUID | str,
    capability: str,
) -> bool:
    return get_live_control_grant(db, session_id=session_id, capability=capability) is not None


def live_control_session_capability_available(session: LiveControlSession, *, capability: str) -> bool:
    """Project a preflight capability from one catalogd session snapshot."""

    facts = session.catalog_facts
    if not isinstance(facts, dict):
        raise ValueError("session does not contain catalog snapshot facts")
    latest_run = facts.get("latest_run")
    if not isinstance(latest_run, dict) or latest_run.get("ended_at") is not None:
        return False
    connections = facts.get("connections")
    if not isinstance(connections, list) or not connections or not isinstance(connections[0], dict):
        return False
    connection = connections[0]
    column = {
        "send": "can_send_input",
        "interrupt": "can_interrupt",
        "terminate": "can_terminate",
    }.get(capability)
    if column is None:
        raise ValueError(f"unknown live control capability: {capability}")
    return connection.get("state") == "attached" and connection.get("released_at") is None and int(connection.get(column) or 0) == 1


def live_session_input_block_reason(db: Session, session: LiveControlSession) -> str | None:
    if normalize_utc(session.closed_at) is not None:
        return "session_closed"
    if isinstance(session.catalog_facts, dict):
        runtime = session.catalog_facts.get("runtime")
        terminal_state = str(runtime.get("terminal_state") or "").strip() if isinstance(runtime, dict) else ""
        if terminal_state == "user_closed":
            return "session_closed"
        latest_run = session.catalog_facts.get("latest_run")
        if isinstance(latest_run, dict) and latest_run.get("ended_at") is not None:
            return "run_ended"
        return None
    return live_control_command_block_reason(db, session_id=session.id)


async def live_control_session_activity_state(session_id: UUID | str, *, owner_id: int) -> str | None:
    """The served activity state for one session, or None when unreadable.

    Read from catalogd's projection, which is the same answer the queue drain
    uses to decide whether an input may be dispatched, so the router and the
    drain cannot disagree about whether a turn is running.

    Both input semantics need it. A turn start is dispatched only at an observed turn
    boundary: the providers answer a mid-turn send by parking the text in
    whatever volatile queue they keep for mid-turn input, which is not durable
    and looks exactly like a completed delivery. A steer is defined as entering a
    running turn, so anything else is refused rather than silently upgraded to
    a new turn.

    `None` means the catalog could not answer. Callers must treat that as
    unknown, never as idle.
    """

    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        return None
    try:
        result = await catalogd.call(
            "session.input.activity.read.v2",
            {"session_id": str(session_id), "owner_id": int(owner_id)},
            timeout_seconds=1.0,
        )
    except Exception:
        logger.warning("Could not read served activity for session %s", session_id, exc_info=True)
        return None
    if not isinstance(result, dict) or result.get("found") is not True:
        return None
    state = result.get("activity_state")
    return str(state) if isinstance(state, str) and state else None


def _is_transient_delivery_failure(result: "ManagedControlDispatchResult") -> bool:
    """May this input be retried, or has it been consumed?

    Read from typed fields, never error text: matching prose is how a reworded
    message silently starts eating user input.

    Retry is confined to *precondition* failures — the control path was not
    available, so nothing was sent. That is the only
    surface where retry is unambiguously safe, and it is the one the reported
    incident lands on: a peer whose channel was momentarily down.

    Everything past that point is consumed, deliberately:

    - After a transport failure the websocket may have written the frame
      before raising. The engine fences a reused command id, but a requeue
      needs a fresh one (see `_drain_attempt_request_id`), so a retry would
      risk injecting the prompt twice.
    - A provider that saw the input and refused it should not be retried at all,
      except for an adapter's turn_active: it refused only because its turn was
      still running, the model never saw the text, and the boundary drain is
      the delivery it is waiting for.

    Dropping a message is bad; delivering it twice is worse.
    """

    from zerg.services.managed_control_dispatcher import DISPATCH_FAILURE_PRECONDITION

    if getattr(result, "failure_kind", None) != DISPATCH_FAILURE_PRECONDITION:
        return False
    return str(getattr(result, "failure_reason", "") or "") in RETRYABLE_SEND_PRECONDITIONS


# Refusals a later attempt can plausibly satisfy, so a turn start's durable receipt
# goes back to the queue: catalogd grant refusals for a control path that has
# not converged yet, and the adapter's turn_active (its turn started after the
# observed boundary). The boundary drain and the OMP/Pi native-send path share
# this one set.
#
# All describe a control path that has not converged yet and does converge on
# reconnect. Deliberately excluded: unsupported, session_closed, run_ended,
# identity_diverged, control_head_rejected, not_granted — all
# decisions about this session that waiting will not change.
# Engine claim budgets for durable Antigravity input dispatches.
# A turn start (`6.0s`) sits inside the engine RPC budget (`10s`), the HTTP route wait
# budget (`10.0s`), and `RequestTimeoutMiddleware` (`15.0s`).
# A steer (`30.0s`) runs inside a shielded background task (`35s` RPC < `90s`
# `delivering` sweeper), allowing mid-turn steers across 15-30s tool calls.
ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS = 6.0
ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS = 10
ANTIGRAVITY_STEER_CLAIM_WAIT_SECS = 30.0
ANTIGRAVITY_STEER_RPC_TIMEOUT_SECS = 35

RETRYABLE_SEND_PRECONDITIONS = frozenset(
    {
        "control_unavailable",
        "connection_unavailable",
        "control_head_missing",
        "lease_expired",
        "identity_unbound",
        # The adapter saw its turn running or atomically withdrew an unclaimed
        # inbox file before any hook/launcher took it; nothing reached the model.
        "turn_active",
        "input_not_claimed",
    }
)


def _drain_attempt_request_id(receipt: Mapping[str, Any]) -> str:
    """The receipt id on its first drain attempt, then one id per requeue."""

    from zerg.services.send_command_identity import drain_attempt_request_id

    return drain_attempt_request_id(str(receipt["id"]), receipt.get("error_json"))


async def wake_next_live_catalog_input(session_id: UUID | str) -> bool:
    """Claim and dispatch one queued hot receipt after a terminal signal."""

    from zerg.services.catalogd_supervisor import get_catalogd_client
    from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_COMMAND_SEND_TEXT
    from zerg.services.managed_control_dispatcher import dispatch_managed_control_command
    from zerg.services.runtime_admission import runtime_admission
    from zerg.services.session_kernel_projection import session_lock_scope_id
    from zerg.services.session_locks import session_lock_manager

    admitted, _admission = await runtime_admission().try_admit(path="background:live-input")
    if not admitted:
        return False
    try:
        catalogd = get_catalogd_client()
        if catalogd is None:
            return False

        request_id = uuid4().hex
        lock_scope_id = session_lock_scope_id(session_id)
        if not await session_lock_manager.acquire(session_id=lock_scope_id, holder=request_id, ttl_seconds=300):
            return False
        try:
            claimed = await catalogd.call(
                "session.input.claim.v2",
                {"session_id": str(session_id), "delivery_request_id": request_id},
                timeout_seconds=1.0,
            )
        except Exception:
            logger.warning("Failed to claim queued catalog input for session %s", session_id, exc_info=True)
            await session_lock_manager.release(lock_scope_id, request_id)
            return False
        session_payload = claimed.get("session")
        receipt = claimed.get("receipt")
        if claimed.get("claimed") is not True or not isinstance(session_payload, dict) or not isinstance(receipt, dict):
            await session_lock_manager.release(lock_scope_id, request_id)
            return False
        session = LiveControlSession(
            id=UUID(str(session_payload["id"])),
            provider=str(session_payload["provider"]),
            device_id=session_payload.get("device_id"),
            device_name=session_payload.get("device_name"),
            cwd=session_payload.get("cwd"),
            project=session_payload.get("project"),
            git_repo=session_payload.get("git_repo"),
            git_branch=session_payload.get("git_branch"),
            ended_at=session_payload.get("ended_at"),
            closed_at=session_payload.get("closed_at"),
            close_reason=session_payload.get("close_reason"),
            permission_mode=str(session_payload.get("permission_mode") or "bypass"),
            primary_thread_id=(UUID(str(session_payload["primary_thread_id"])) if session_payload.get("primary_thread_id") else None),
            command_family="live_control",
        )

        is_antigravity = str(session.provider or "").strip().lower() == "antigravity"
        drain_payload: dict[str, Any] = {"text": str(receipt.get("text") or "")}
        if is_antigravity:
            drain_payload["wait_claimed_secs"] = ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS
        dispatched_at = datetime.now(timezone.utc)
        result = await dispatch_managed_control_command(
            db=None,  # type: ignore[arg-type] -- catalog mode validates through catalogd.
            owner_id=int(receipt["owner_id"]),
            session=session,  # type: ignore[arg-type] -- bounded DTO matches the dispatcher contract.
            timeout_secs=ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS if is_antigravity else 15,
            command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
            payload=drain_payload,
            # Seed the engine command id from the durable receipt, not this
            # attempt's claim token, so the id is deterministic per attempt.
            # Only definite non-deliveries are ever requeued (an ambiguous
            # outcome keeps the receipt delivering and is never replayed), so a
            # retry cannot inject twice. A retry still needs its own id: when
            # the earlier attempt reached the engine and was refused
            # (turn_active, a detached extension), the engine's durable command
            # receipt remembers that id and would answer a replay with the old
            # refusal.
            request_id=_drain_attempt_request_id(receipt),
            run_id=None,
        )
        data = dict(result.data or {})
        if not result.ok or int(data.get("exit_code", 1)) != 0:
            if result.failure_reason == "indeterminate":
                # The provider may have consumed this input. Preserve the
                # delivering receipt: neither failure nor replay is justified.
                await session_lock_manager.release(lock_scope_id, request_id)
                return False
            delivery_error = str(result.error or data.get("stderr") or "queued send failed")[:500]
            # A transport that was never reachable did not reject the input; it
            # never saw it. Returning the receipt to the queue makes an offline or
            # briefly-disconnected machine deliver late instead of dropping the
            # message. A provider that actually refused the input is terminal.
            outcome = "queued" if _is_transient_delivery_failure(result) else "failed"
            try:
                await finish_input_receipt(
                    receipt_id=str(receipt["id"]),
                    delivery_request_id=request_id,
                    status=outcome,
                    error=delivery_error,
                )
            finally:
                await session_lock_manager.release(lock_scope_id, request_id)
            return False

        await finish_input_receipt(
            receipt_id=str(receipt["id"]),
            delivery_request_id=request_id,
            status="delivered",
            durable_event_id=dispatched_event_id(data),
        )
        from zerg.services.session_chat_impl import schedule_release_after_send

        schedule_release_after_send(
            data,
            session_id=session.id,
            lock_scope_id=lock_scope_id,
            request_id=request_id,
            dispatched_at=dispatched_at,
        )
        return True
    finally:
        await runtime_admission().release()


async def run_live_catalog_input_recovery_loop() -> None:
    """Recover queued hot receipts without ever opening the cold database."""

    from zerg.services.catalogd_supervisor import get_catalogd_client

    interval = 5.0
    while True:
        try:
            await asyncio.sleep(interval)
            catalogd = get_catalogd_client()
            if catalogd is None:
                continue
            queued = await catalogd.call(
                "session.input.queued.list.v2",
                {"limit": 100},
                timeout_seconds=_INPUT_RECOVERY_CATALOG_TIMEOUT_SECONDS,
            )
            if int(queued.get("stale_delivering_count") or 0) > 0:
                await catalogd.call(
                    "session.input.sweep_stale.v2",
                    {"limit": 100},
                    timeout_seconds=_INPUT_RECOVERY_CATALOG_TIMEOUT_SECONDS,
                )
            for session_id in queued.get("session_ids", []):
                await wake_next_live_catalog_input(session_id)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("Live catalog input recovery tick failed")
