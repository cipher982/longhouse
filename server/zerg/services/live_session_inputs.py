"""Hot-lane receipts for user text input control work."""

from __future__ import annotations

import json
import logging
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Any
from uuid import UUID
from uuid import uuid4

from sqlalchemy import and_
from sqlalchemy import or_
from sqlalchemy.orm import Session

import zerg.database as database_module
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.services.session_inputs import DELIVERING_STALE_AFTER_SECS
from zerg.services.session_inputs import INPUT_STATUS_CANCELLED
from zerg.services.session_inputs import INPUT_STATUS_DELIVERED
from zerg.services.session_inputs import INPUT_STATUS_DELIVERING
from zerg.services.session_inputs import INPUT_STATUS_FAILED
from zerg.services.session_inputs import INPUT_STATUS_QUEUED
from zerg.services.session_inputs import RECENT_CANCELLED_WINDOW_SECS
from zerg.services.session_inputs import RECENT_FAILED_WINDOW_SECS
from zerg.services.session_turns import SESSION_TURN_STATE_ACTIVE
from zerg.services.session_turns import SESSION_TURN_STATE_CANCELLED
from zerg.services.session_turns import SESSION_TURN_STATE_DRAINING
from zerg.services.session_turns import SESSION_TURN_STATE_QUEUED
from zerg.services.session_turns import SESSION_TURN_STATE_STARTING
from zerg.utils.time import normalize_utc

logger = logging.getLogger(__name__)

RECENT_DELIVERED_WINDOW_SECS = 5 * 60
# Delivered user sends that never became a transcript row stay listed past the
# recent window: a client renders them at their receipt time, since nothing
# else shows them. Newest first, per session.
UNLINKED_DELIVERED_HISTORY_LIMIT = 50

NONTERMINAL_CONSOLE_TURN_STATES = frozenset(
    {
        SESSION_TURN_STATE_QUEUED,
        SESSION_TURN_STATE_STARTING,
        SESSION_TURN_STATE_ACTIVE,
        SESSION_TURN_STATE_DRAINING,
    }
)


class LiveInputPayloadConflict(ValueError):
    """A request id was reused for a different semantic input."""


class LiveInputReceiptUnavailable(RuntimeError):
    """The receipt authority could not answer a read request."""


@dataclass(frozen=True)
class LiveInputAttachmentSummary:
    filename: str
    mime_type: str
    byte_size: int


@dataclass(frozen=True)
class LiveInputReceiptSnapshot:
    id: str
    owner_id: int
    session_id: str
    provider: str
    text: str
    intent: str
    status: str
    client_request_id: str | None
    origin: str = "user"
    payload_digest: str | None = None
    archive_session_input_id: int | None = None
    durable_event_id: str | None = None
    durable_event_at: datetime | None = None
    delivery_request_id: str | None = None
    error_json: str | None = None
    turn: dict[str, Any] | None = None
    created_at: datetime | None = None
    updated_at: datetime | None = None
    attachments: tuple[LiveInputAttachmentSummary, ...] = ()


def _session_key(session_id: UUID | str) -> str:
    return str(session_id)


def _clean_str(value: Any) -> str | None:
    text = str(value or "").strip()
    return text or None


def _json_or_none(value: dict[str, Any] | None) -> str | None:
    if value is None:
        return None
    return json.dumps(value, sort_keys=True)


def _snapshot(row: LiveSessionInputReceipt) -> LiveInputReceiptSnapshot:
    return LiveInputReceiptSnapshot(
        id=str(row.id),
        owner_id=int(row.owner_id),
        session_id=str(row.session_id),
        provider=str(row.provider),
        text=str(row.text or ""),
        intent=str(row.intent or "auto"),
        status=str(row.status or "created"),
        client_request_id=row.client_request_id,
        payload_digest=row.payload_digest,
        origin=str(getattr(row, "origin", None) or "user"),
        archive_session_input_id=(int(row.archive_session_input_id) if row.archive_session_input_id is not None else None),
        durable_event_id=getattr(row, "durable_event_id", None),
        durable_event_at=normalize_utc(getattr(row, "durable_event_at", None)) if getattr(row, "durable_event_at", None) else None,
        delivery_request_id=row.delivery_request_id,
        error_json=row.error_json,
        created_at=normalize_utc(row.created_at),
        updated_at=normalize_utc(row.updated_at),
    )


def _snapshot_from_rpc(value: dict[str, Any]) -> LiveInputReceiptSnapshot:
    raw_attachments = value.get("attachments")
    if not isinstance(raw_attachments, list):
        raw_attachments = []
    return LiveInputReceiptSnapshot(
        id=str(value["id"]),
        owner_id=int(value["owner_id"]),
        session_id=str(value["session_id"]),
        provider=str(value["provider"]),
        text=str(value.get("text") or ""),
        intent=str(value.get("intent") or "auto"),
        status=str(value.get("status") or "created"),
        client_request_id=value.get("client_request_id"),
        origin=str(value.get("origin") or "user"),
        payload_digest=value.get("payload_digest"),
        archive_session_input_id=value.get("archive_session_input_id"),
        durable_event_id=str(value["durable_event_id"]) if value.get("durable_event_id") is not None else None,
        durable_event_at=(normalize_utc(datetime.fromisoformat(value["durable_event_at"])) if value.get("durable_event_at") else None),
        delivery_request_id=value.get("delivery_request_id"),
        error_json=value.get("error_json"),
        attachments=tuple(
            LiveInputAttachmentSummary(
                filename=str(attachment.get("filename") or "image"),
                mime_type=str(attachment.get("mime_type") or "application/octet-stream"),
                byte_size=int(attachment.get("byte_size") or 0),
            )
            for attachment in raw_attachments
            if isinstance(attachment, dict)
        ),
        turn=(dict(value["turn"]) if isinstance(value.get("turn"), dict) else None),
        created_at=(normalize_utc(datetime.fromisoformat(value["created_at"])) if value.get("created_at") else None),
        updated_at=(normalize_utc(datetime.fromisoformat(value["updated_at"])) if value.get("updated_at") else None),
    )


def get_live_input_receipt_by_client_request(
    db: Session,
    *,
    owner_id: int,
    session_id: UUID | str,
    client_request_id: str | None,
) -> LiveInputReceiptSnapshot | None:
    client_key = _clean_str(client_request_id)
    if client_key is None:
        return None
    row = (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.owner_id == int(owner_id),
            LiveSessionInputReceipt.session_id == _session_key(session_id),
            LiveSessionInputReceipt.client_request_id == client_key,
        )
        .first()
    )
    return _snapshot(row) if row is not None else None


def load_live_input_receipt_by_id(
    db: Session,
    *,
    receipt_id: str,
) -> LiveInputReceiptSnapshot | None:
    row = db.query(LiveSessionInputReceipt).filter(LiveSessionInputReceipt.id == str(receipt_id)).first()
    return _snapshot(row) if row is not None else None


def list_recent_live_input_receipts(db: Session, *, session_id: UUID | str) -> list[LiveInputReceiptSnapshot]:
    now = datetime.now(timezone.utc)
    failed_cutoff = now - timedelta(seconds=RECENT_FAILED_WINDOW_SECS)
    cancelled_cutoff = now - timedelta(seconds=RECENT_CANCELLED_WINDOW_SECS)
    delivered_cutoff = now - timedelta(seconds=RECENT_DELIVERED_WINDOW_SECS)
    # Console can mark delivery complete when its turn starts. Keep its receipt
    # discoverable until that turn reaches a terminal state.
    # A cancelled Console turn is terminal, but remains visible to remote
    # clients for a short window.
    nonterminal_console_receipt_ids = db.query(LiveConsoleTurn.receipt_id).filter(
        LiveConsoleTurn.session_id == _session_key(session_id),
        LiveConsoleTurn.state.in_(NONTERMINAL_CONSOLE_TURN_STATES),
    )
    cancelled_console_receipt_ids = db.query(LiveConsoleTurn.receipt_id).filter(
        LiveConsoleTurn.session_id == _session_key(session_id),
        LiveConsoleTurn.state == SESSION_TURN_STATE_CANCELLED,
    )
    rows = (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.session_id == _session_key(session_id),
            (
                (LiveSessionInputReceipt.status == INPUT_STATUS_QUEUED)
                | (LiveSessionInputReceipt.status == INPUT_STATUS_DELIVERING)
                | ((LiveSessionInputReceipt.status == INPUT_STATUS_FAILED) & (LiveSessionInputReceipt.updated_at >= failed_cutoff))
                | (
                    (LiveSessionInputReceipt.status == INPUT_STATUS_CANCELLED)
                    & (LiveSessionInputReceipt.updated_at >= cancelled_cutoff)
                    & LiveSessionInputReceipt.id.in_(cancelled_console_receipt_ids)
                )
                | ((LiveSessionInputReceipt.status == INPUT_STATUS_DELIVERED) & (LiveSessionInputReceipt.updated_at >= delivered_cutoff))
                | (LiveSessionInputReceipt.id.in_(nonterminal_console_receipt_ids))
                | (LiveSessionInputReceipt.origin == "longhouse")
            ),
        )
        .order_by(LiveSessionInputReceipt.created_at.asc(), LiveSessionInputReceipt.id.asc())
        .all()
    )
    # A user send (or steer) the provider never recorded has no transcript row,
    # so its receipt is the only record of it. Wake turns are Longhouse's own
    # notices, not messages anyone typed.
    wake_receipt_ids = db.query(LiveConsoleTurn.receipt_id).filter(
        LiveConsoleTurn.session_id == _session_key(session_id),
        LiveConsoleTurn.origin == "wake",
        LiveConsoleTurn.receipt_id.isnot(None),
    )
    unlinked_delivered = (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.session_id == _session_key(session_id),
            LiveSessionInputReceipt.status == INPUT_STATUS_DELIVERED,
            LiveSessionInputReceipt.durable_event_id.is_(None),
            (LiveSessionInputReceipt.origin.is_(None)) | (LiveSessionInputReceipt.origin == "user"),
            ~LiveSessionInputReceipt.id.in_(wake_receipt_ids),
        )
        .order_by(LiveSessionInputReceipt.created_at.desc(), LiveSessionInputReceipt.id.desc())
        .limit(UNLINKED_DELIVERED_HISTORY_LIMIT)
        .all()
    )
    listed = {row.id for row in rows}
    rows.extend(row for row in unlinked_delivered if row.id not in listed)
    rows.sort(key=lambda row: (normalize_utc(row.created_at), row.id))
    return [_snapshot(row) for row in rows]


def count_live_queued_receipts(db: Session, *, session_id: UUID | str) -> int:
    return (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.session_id == _session_key(session_id),
            LiveSessionInputReceipt.status == INPUT_STATUS_QUEUED,
        )
        .count()
    )


def _console_queued_receipt_ids_waiting_on_active_turn(
    db: Session,
    *,
    session_id: UUID | str | None = None,
):
    """Queued Console-turn receipts whose thread currently has an active turn.

    Console manages its own FIFO turn queue via ``LiveConsoleTurn``; a follow-up
    parked behind a long-running ``/swarm`` or ``/goal`` turn is not abandoned
    and must not be swept or expired by the Helm recovery loop while that turn
    is still active.
    """

    active_threads = db.query(LiveConsoleTurn.thread_id).filter(
        LiveConsoleTurn.state.in_(
            (
                SESSION_TURN_STATE_STARTING,
                SESSION_TURN_STATE_ACTIVE,
                SESSION_TURN_STATE_DRAINING,
            )
        ),
    )
    if session_id is not None:
        active_threads = active_threads.filter(LiveConsoleTurn.session_id == _session_key(session_id))
    query = db.query(LiveConsoleTurn.receipt_id).filter(
        LiveConsoleTurn.state == SESSION_TURN_STATE_QUEUED,
        LiveConsoleTurn.receipt_id.isnot(None),
        LiveConsoleTurn.thread_id.in_(active_threads),
    )
    if session_id is not None:
        query = query.filter(LiveConsoleTurn.session_id == _session_key(session_id))
    return query


def _queued_receipt_expired_clause(observed_at: datetime):
    cutoff = observed_at - MAX_DELIVERY_AGE
    return or_(
        and_(
            LiveSessionInputReceipt.expires_at.isnot(None),
            LiveSessionInputReceipt.expires_at < observed_at,
        ),
        and_(
            LiveSessionInputReceipt.expires_at.is_(None),
            LiveSessionInputReceipt.created_at < cutoff,
        ),
    )


def _queued_receipt_fresh_clause(observed_at: datetime):
    cutoff = observed_at - MAX_DELIVERY_AGE
    return or_(
        and_(
            LiveSessionInputReceipt.expires_at.isnot(None),
            LiveSessionInputReceipt.expires_at >= observed_at,
        ),
        and_(
            LiveSessionInputReceipt.expires_at.is_(None),
            LiveSessionInputReceipt.created_at >= cutoff,
        ),
    )


def list_session_ids_with_queued_live_receipts(db: Session, *, limit: int) -> list[UUID]:
    waiting_console = _console_queued_receipt_ids_waiting_on_active_turn(db)
    rows = (
        db.query(LiveSessionInputReceipt.session_id)
        .filter(
            LiveSessionInputReceipt.status == INPUT_STATUS_QUEUED,
            ~LiveSessionInputReceipt.id.in_(waiting_console),
        )
        .distinct()
        .limit(max(1, int(limit)))
        .all()
    )
    session_ids: list[UUID] = []
    for row in rows:
        try:
            session_ids.append(UUID(str(row[0])))
        except (TypeError, ValueError):
            logger.warning("Ignoring queued live input receipt with invalid session_id=%r", row[0])
    return session_ids


def claim_next_live_queued_receipt(
    db: Session,
    *,
    session_id: UUID | str,
    delivery_request_id: str,
    now: datetime | None = None,
) -> LiveInputReceiptSnapshot | None:
    # Age is enforced here, not only after a failed dispatch. A receipt that was
    # never claimable — offline machine, activity that never became drainable —
    # would otherwise sit untouched for hours and then be injected the moment
    # the session woke up. Nobody wants a prompt they sent this morning arriving
    # after lunch.
    observed_at = now or datetime.now(timezone.utc)
    expire_stale_live_receipts(db, session_id=session_id, now=observed_at)
    waiting_console = _console_queued_receipt_ids_waiting_on_active_turn(db, session_id=session_id)
    candidate = (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.session_id == _session_key(session_id),
            LiveSessionInputReceipt.status == INPUT_STATUS_QUEUED,
            ~LiveSessionInputReceipt.id.in_(waiting_console),
            _queued_receipt_fresh_clause(observed_at),
        )
        .order_by(LiveSessionInputReceipt.created_at.asc(), LiveSessionInputReceipt.id.asc())
        .first()
    )
    if candidate is None:
        return None
    now = datetime.now(timezone.utc)
    claimed = (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.id == candidate.id,
            LiveSessionInputReceipt.status == INPUT_STATUS_QUEUED,
        )
        .update(
            {
                "status": INPUT_STATUS_DELIVERING,
                "delivery_request_id": str(delivery_request_id),
                "updated_at": now,
            },
            synchronize_session="fetch",
        )
    )
    db.commit()
    if claimed != 1:
        return None
    return load_live_input_receipt_by_id(db, receipt_id=str(candidate.id))


def mark_live_receipt_delivered_with_projection(
    db: Session,
    *,
    receipt_id: str,
    delivery_request_id: str,
) -> LiveInputReceiptSnapshot | None:
    row = db.query(LiveSessionInputReceipt).filter(LiveSessionInputReceipt.id == str(receipt_id)).first()
    if row is None:
        return None
    row.status = INPUT_STATUS_DELIVERED
    row.delivery_request_id = str(delivery_request_id)
    row.error_json = None
    row.updated_at = datetime.now(timezone.utc)
    db.commit()
    return _snapshot(row)


def mark_live_receipt_failed(
    db: Session,
    *,
    receipt_id: str,
    error: str,
) -> LiveInputReceiptSnapshot | None:
    row = db.query(LiveSessionInputReceipt).filter(LiveSessionInputReceipt.id == str(receipt_id)).first()
    if row is None:
        return None
    row.status = INPUT_STATUS_FAILED
    row.error_json = _json_or_none({"message": str(error or "session input delivery failed")[:500]})
    row.updated_at = datetime.now(timezone.utc)
    db.commit()
    return _snapshot(row)


# How long an undelivered input stays worth delivering.
#
# This is the real bound, and it is age rather than attempts because attempts
# measure retry cadence, not user intent. The recovery loop wakes every 5s, so
# an attempt budget would expire in well under a minute for a machine that is
# merely asleep — while a session whose activity never becomes drainable would
# never burn an attempt at all. Age answers the actual question: is this still
# something the sender wants injected?
MAX_DELIVERY_AGE = timedelta(minutes=30)

# Backstop against a receipt that somehow churns without aging out. Generous on
# purpose: it exists to stop a hot spin, not to express policy.
MAX_DELIVERY_ATTEMPTS = 200


# Any delivering receipt older than this has outlived every bounded Machine
# Agent reply (the arithmetic is at DELIVERING_STALE_AFTER_SECS) and is settled
# by the background sweeper so it cannot sit in delivering forever.
DELIVERING_STALE_AFTER = timedelta(seconds=DELIVERING_STALE_AFTER_SECS)


def _starting_console_turn_receipt_ids(db: Session):
    """Receipts whose Console turn is still starting.

    The turn settles these when its dispatch is replayed. Failing the receipt
    first would show "Not delivered" for an input that can still be delivered.
    """

    return db.query(LiveConsoleTurn.receipt_id).filter(
        LiveConsoleTurn.state == SESSION_TURN_STATE_STARTING,
        LiveConsoleTurn.receipt_id.isnot(None),
    )


def count_stale_delivering_live_receipts(
    db: Session,
    *,
    now: datetime | None = None,
) -> int:
    observed_at = now or datetime.now(timezone.utc)
    cutoff = observed_at - DELIVERING_STALE_AFTER
    return (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.status == INPUT_STATUS_DELIVERING,
            LiveSessionInputReceipt.updated_at < cutoff,
            ~LiveSessionInputReceipt.id.in_(_starting_console_turn_receipt_ids(db)),
        )
        .count()
    )


def _stale_delivering_error_payload(raw_error_json: str | None) -> dict[str, Any]:
    parsed: dict[str, Any] | None = None
    if isinstance(raw_error_json, str) and raw_error_json.strip():
        try:
            candidate = json.loads(raw_error_json)
            if isinstance(candidate, dict):
                parsed = candidate
        except ValueError:
            parsed = None
    if parsed is not None:
        code = str(parsed.get("code") or parsed.get("error_code") or "").strip()
        message = str(parsed.get("message") or parsed.get("error") or "").strip()
        if code in {"runtime_draining", "runtime_restarting"}:
            return {
                "code": code,
                "message": (message or "Runtime was restarting before dispatch completed.")[:500],
                "reason": "delivering_expired",
            }
        if message:
            return {
                "code": "delivery_unknown",
                "message": message[:500],
                "reason": "delivering_expired",
            }
    return {
        "code": "delivery_unknown",
        "message": "Input dispatch did not complete before the server deadline; check the transcript before resending.",
        "reason": "delivering_expired",
    }


def sweep_stale_delivering_live_receipts(
    db: Session,
    *,
    session_id: UUID | str | None = None,
    limit: int = 100,
    now: datetime | None = None,
) -> int:
    """Settle delivering receipts that outlived all server dispatch budgets."""

    observed_at = now or datetime.now(timezone.utc)
    cutoff = observed_at - DELIVERING_STALE_AFTER
    query = db.query(LiveSessionInputReceipt).filter(
        LiveSessionInputReceipt.status == INPUT_STATUS_DELIVERING,
        LiveSessionInputReceipt.updated_at < cutoff,
        ~LiveSessionInputReceipt.id.in_(_starting_console_turn_receipt_ids(db)),
    )
    if session_id is not None:
        query = query.filter(LiveSessionInputReceipt.session_id == _session_key(session_id))
    rows = query.order_by(LiveSessionInputReceipt.updated_at.asc(), LiveSessionInputReceipt.id.asc()).limit(max(1, int(limit))).all()
    for row in rows:
        row.status = INPUT_STATUS_FAILED
        row.error_json = _json_or_none(_stale_delivering_error_payload(row.error_json))
        row.updated_at = observed_at
    if rows:
        db.commit()
    return len(rows)


ACTIVE_TURN_EXPIRY_REFRESH_STEP = timedelta(minutes=5)


def extend_active_turn_live_receipts(
    db: Session,
    *,
    session_id: UUID | str,
    now: datetime | None = None,
) -> int:
    """Pause queued-input expiry while a session's turn is actively executing.

    Rolling ``expires_at`` forward keeps queued follow-ups alive through long
    running turns (``/swarm``, ``/goal``, training runs) while still expiring
    them ``MAX_DELIVERY_AGE`` after the session goes offline or stops reporting
    live activity. Writes are throttled to at most once per refresh step.
    """

    observed_at = now or datetime.now(timezone.utc)
    target_expires_at = observed_at + MAX_DELIVERY_AGE
    refresh_before = target_expires_at - ACTIVE_TURN_EXPIRY_REFRESH_STEP
    waiting_console = _console_queued_receipt_ids_waiting_on_active_turn(db, session_id=session_id)
    rows = (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.session_id == _session_key(session_id),
            LiveSessionInputReceipt.status == INPUT_STATUS_QUEUED,
            ~LiveSessionInputReceipt.id.in_(waiting_console),
            or_(
                LiveSessionInputReceipt.expires_at.is_(None),
                LiveSessionInputReceipt.expires_at < refresh_before,
            ),
        )
        .all()
    )
    for row in rows:
        row.expires_at = target_expires_at
        row.updated_at = observed_at
    if rows:
        db.commit()
    return len(rows)


def expire_stale_live_receipts(
    db: Session,
    *,
    session_id: UUID | str,
    now: datetime | None = None,
) -> int:
    """Fail queued or wedged delivering receipts that can no longer settle in time.

    Claimability checks may reject an offline or non-drainable session before
    ``claim_next_live_queued_receipt`` gets to its age predicate. Expire those
    rows explicitly so the recovery loop does not keep paying the catalog
    writer cost for an input that can never be delivered.
    """

    observed_at = now or datetime.now(timezone.utc)
    swept_delivering = sweep_stale_delivering_live_receipts(
        db,
        session_id=session_id,
        now=observed_at,
    )
    waiting_console = _console_queued_receipt_ids_waiting_on_active_turn(db, session_id=session_id)
    rows = (
        db.query(LiveSessionInputReceipt)
        .filter(
            LiveSessionInputReceipt.session_id == _session_key(session_id),
            LiveSessionInputReceipt.status == INPUT_STATUS_QUEUED,
            ~LiveSessionInputReceipt.id.in_(waiting_console),
            _queued_receipt_expired_clause(observed_at),
        )
        .all()
    )
    for row in rows:
        attempts = int(row.delivery_attempts or 0)
        row.status = INPUT_STATUS_FAILED
        row.error_json = _json_or_none(
            {
                "message": "session input expired before delivery",
                "attempts": attempts,
                "reason": "delivery_expired",
            }
        )
        row.updated_at = observed_at
    if rows:
        db.commit()
    return len(rows) + swept_delivering


def requeue_live_receipt(
    db: Session,
    *,
    receipt_id: str,
    error: str,
    now: datetime | None = None,
) -> tuple[LiveInputReceiptSnapshot | None, bool]:
    """Return a claimed receipt to the queue after a transient failure.

    Returns ``(snapshot, requeued)``. ``requeued`` is False once the input has
    aged out or exhausted the attempt backstop, in which case it is failed so
    the queue can move past it rather than blocking every later input behind one
    that will never land.

    Clearing ``delivery_request_id`` is what makes the receipt claimable again;
    the recovery loop then takes it in ``created_at`` order like any other
    queued input.
    """

    row = db.query(LiveSessionInputReceipt).filter(LiveSessionInputReceipt.id == str(receipt_id)).first()
    if row is None:
        return None, False
    observed_at = now or datetime.now(timezone.utc)
    attempts = int(row.delivery_attempts or 0) + 1
    row.delivery_attempts = attempts
    row.updated_at = observed_at
    message = str(error or "session input delivery failed")[:500]

    expires_at = normalize_utc(row.expires_at)
    created_at = normalize_utc(row.created_at)
    if expires_at is not None:
        aged_out = observed_at > expires_at
    else:
        aged_out = created_at is not None and (observed_at - created_at) > MAX_DELIVERY_AGE
    exhausted = attempts >= MAX_DELIVERY_ATTEMPTS
    if aged_out or exhausted:
        row.status = INPUT_STATUS_FAILED
        row.error_json = _json_or_none(
            {
                "message": message,
                "attempts": attempts,
                "reason": "delivery_expired" if aged_out else "max_delivery_attempts",
            }
        )
        db.commit()
        return _snapshot(row), False

    row.status = INPUT_STATUS_QUEUED
    row.delivery_request_id = None
    row.error_json = _json_or_none({"message": message, "attempts": attempts, "reason": "transient"})
    db.commit()
    return _snapshot(row), True


def upsert_live_input_receipt(
    db: Session,
    *,
    owner_id: int,
    session_id: UUID | str,
    provider: str,
    text: str,
    intent: str,
    status: str,
    client_request_id: str | None,
    payload_digest: str | None = None,
    device_id: str | None = None,
    thread_id: UUID | str | None = None,
    archive_session_input_id: int | None = None,
    control_command_id: str | None = None,
    delivery_request_id: str | None = None,
    error: dict[str, Any] | None = None,
    expires_at: datetime | None = None,
    now: datetime | None = None,
) -> LiveSessionInputReceipt:
    """Create or refresh a live input receipt by the public idempotency key."""

    session_key = _session_key(session_id)
    client_key = _clean_str(client_request_id)
    row = None
    if client_key is not None:
        row = (
            db.query(LiveSessionInputReceipt)
            .filter(
                LiveSessionInputReceipt.owner_id == int(owner_id),
                LiveSessionInputReceipt.session_id == session_key,
                LiveSessionInputReceipt.client_request_id == client_key,
            )
            .first()
        )
    normalized_intent = _clean_str(intent) or "auto"
    if row is not None and (
        row.text != str(text or "")
        or row.intent != normalized_intent
        or (payload_digest is not None and row.payload_digest != payload_digest)
    ):
        raise LiveInputPayloadConflict("client_request_id was reused with different content")
    if row is None:
        row = LiveSessionInputReceipt(id=str(uuid4()), origin="user")
        db.add(row)

    row.owner_id = int(owner_id)
    row.session_id = session_key
    row.thread_id = _clean_str(thread_id)
    row.provider = _clean_str(provider) or "unknown"
    row.device_id = _clean_str(device_id)
    row.client_request_id = client_key
    row.intent = normalized_intent
    row.status = _clean_str(status) or "created"
    row.text = str(text or "")
    if payload_digest is not None:
        row.payload_digest = payload_digest
    if archive_session_input_id is not None:
        row.archive_session_input_id = int(archive_session_input_id)
    if control_command_id is not None:
        row.control_command_id = _clean_str(control_command_id)
    if delivery_request_id is not None:
        row.delivery_request_id = _clean_str(delivery_request_id)
    row.error_json = _json_or_none(error)
    row.expires_at = normalize_utc(expires_at)
    row.updated_at = normalize_utc(now) or datetime.now(timezone.utc)
    return row


async def record_live_input_receipt_best_effort(
    *,
    owner_id: int,
    session_id: UUID | str,
    provider: str,
    text: str,
    intent: str,
    status: str,
    client_request_id: str | None,
    payload_digest: str | None = None,
    device_id: str | None = None,
    thread_id: UUID | str | None = None,
    archive_session_input_id: int | None = None,
    control_command_id: str | None = None,
    delivery_request_id: str | None = None,
    enqueue_archive_projection: bool = False,
    error: dict[str, Any] | None = None,
    expires_at: datetime | None = None,
) -> str | None:
    """Best-effort additive live receipt write for archive-backed paths."""

    if not database_module.live_store_configured():
        return None
    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        return None
    try:
        result = await catalogd.call(
            "session.input.receipt.upsert.v2",
            {
                "receipt": {
                    "owner_id": owner_id,
                    "session_id": str(session_id),
                    "provider": provider,
                    "text": text,
                    "intent": intent,
                    "status": status,
                    "client_request_id": client_request_id,
                    "payload_digest": payload_digest,
                    "device_id": device_id,
                    "thread_id": str(thread_id) if thread_id is not None else None,
                    "archive_session_input_id": archive_session_input_id,
                    "control_command_id": control_command_id,
                    "delivery_request_id": delivery_request_id,
                    "enqueue_archive_projection": enqueue_archive_projection,
                    "error": error,
                    "expires_at": expires_at.isoformat() if expires_at is not None else None,
                }
            },
            timeout_seconds=1.0,
        )
        receipt = result.get("receipt")
        return str(receipt["id"]) if isinstance(receipt, dict) else None
    except Exception:
        logger.warning("Failed to record catalog input receipt for session %s", session_id, exc_info=True)
        return None


def _record_live_input_receipt(
    live_db: Session,
    *,
    owner_id: int,
    session_id: UUID | str,
    provider: str,
    text: str,
    intent: str,
    status: str,
    client_request_id: str | None,
    device_id: str | None,
    thread_id: UUID | str | None,
    archive_session_input_id: int | None,
    control_command_id: str | None,
    delivery_request_id: str | None,
    enqueue_archive_projection: bool,
    error: dict[str, Any] | None,
    expires_at: datetime | None,
    payload_digest: str | None = None,
) -> str:
    row = upsert_live_input_receipt(
        live_db,
        owner_id=owner_id,
        session_id=session_id,
        provider=provider,
        text=text,
        intent=intent,
        status=status,
        payload_digest=payload_digest,
        client_request_id=client_request_id,
        device_id=device_id,
        thread_id=thread_id,
        archive_session_input_id=archive_session_input_id,
        control_command_id=control_command_id,
        delivery_request_id=delivery_request_id,
        error=error,
        expires_at=expires_at,
    )
    del enqueue_archive_projection
    return str(row.id)


async def load_live_input_receipt_by_client_request(
    *,
    owner_id: int,
    session_id: UUID | str,
    client_request_id: str | None,
) -> LiveInputReceiptSnapshot | None:
    if not database_module.live_store_configured():
        raise LiveInputReceiptUnavailable("Live input receipt authority is unavailable")
    if not _clean_str(client_request_id):
        return None
    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        raise LiveInputReceiptUnavailable("Live input receipt authority is unavailable")
    try:
        result = await catalogd.call(
            "session.input.receipt.read.v2",
            {
                "owner_id": owner_id,
                "session_id": str(session_id),
                "client_request_id": str(client_request_id).strip(),
            },
            timeout_seconds=1.0,
        )
        receipt = result.get("receipt")
        return _snapshot_from_rpc(receipt) if result.get("found") is True and isinstance(receipt, dict) else None
    except Exception as exc:
        logger.warning("Failed to read catalog input receipt for session %s", session_id, exc_info=True)
        raise LiveInputReceiptUnavailable("Live input receipt authority could not answer") from exc


async def list_recent_live_input_receipts_catalog(
    *,
    session_id: UUID | str,
) -> tuple[list[LiveInputReceiptSnapshot], int] | None:
    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        return None
    try:
        result = await catalogd.call(
            "session.input.recent.list.v2",
            {"session_id": str(session_id)},
            timeout_seconds=1.0,
        )
        receipts = result.get("receipts")
        if not isinstance(receipts, list):
            return None
        return [_snapshot_from_rpc(receipt) for receipt in receipts if isinstance(receipt, dict)], int(result.get("queued_count") or 0)
    except Exception:
        logger.warning("Failed to list catalog input receipts for session %s", session_id, exc_info=True)
        return None


async def withdraw_refused_steer_receipt_catalog(
    *,
    session_id: UUID | str,
    receipt_id: str,
    delivery_request_id: str,
) -> bool:
    """Drop an `auto` steer's receipt so the turn it becomes can take its client_request_id."""

    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        return False
    result = await catalogd.call(
        "session.input.steer.withdraw.v2",
        {"session_id": str(session_id), "receipt_id": str(receipt_id), "delivery_request_id": delivery_request_id},
        timeout_seconds=1.0,
    )
    return result.get("withdrawn") is True


async def cancel_live_queued_receipt_catalog(
    *,
    session_id: UUID | str,
    receipt_id: str,
) -> LiveInputReceiptSnapshot | None:
    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        return None
    result = await catalogd.call(
        "session.input.cancel.v2",
        {"session_id": str(session_id), "receipt_id": str(receipt_id)},
        timeout_seconds=1.0,
    )
    receipt = result.get("receipt")
    return _snapshot_from_rpc(receipt) if result.get("cancelled") is True and isinstance(receipt, dict) else None
