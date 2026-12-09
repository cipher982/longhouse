"""Console turn lifecycle, wake turns, invocation notices, receipts, and interaction DTOs."""

from __future__ import annotations

import json
import logging
from collections.abc import Collection
from collections.abc import Iterable
from collections.abc import Mapping
from datetime import UTC
from datetime import datetime
from typing import Any
from uuid import NAMESPACE_URL
from uuid import UUID
from uuid import uuid4
from uuid import uuid5

from sqlalchemy import or_
from sqlalchemy.orm import Session

from zerg.catalogd.store_mixins._common import _CONSOLE_TURN_FRESHNESS
from zerg.catalogd.store_mixins._common import _as_aware_utc
from zerg.catalogd.store_mixins._common import _bounded_pause_projection
from zerg.catalogd.store_mixins._common import _decode_json_object
from zerg.catalogd.store_mixins._common import _encode_datetime
from zerg.catalogd.store_mixins._common import _open_run_holds_live_ownership
from zerg.catalogd.store_mixins._common import _resolve_session_owner_id
from zerg.catalogd.store_mixins._common import _session_explicitly_belongs_to_owner
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveInteractionRequest
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionInputAttachment
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias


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

    owner_key = _resolve_session_owner_id(orm.connection(), session_id=session_id)
    try:
        owner_id = int(owner_key) if owner_key is not None else None
    except (TypeError, ValueError):
        owner_id = None
    if owner_id is None or not _session_explicitly_belongs_to_owner(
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
    owner_key = _resolve_session_owner_id(orm.connection(), session_id=session_id)
    try:
        owner_id = int(owner_key) if owner_key is not None else None
    except (TypeError, ValueError):
        owner_id = None
    if owner_id is None or not _session_explicitly_belongs_to_owner(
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
