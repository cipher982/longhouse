"""Private implementation helpers for the session_chat router.

Contains all managed-local launch, stream, lock, and dispatch logic that
is too large to live inline in the router endpoints.
"""

from __future__ import annotations

import asyncio
import logging
import time
from dataclasses import dataclass
from datetime import datetime
from datetime import timezone
from uuid import UUID

from fastapi import HTTPException
from fastapi import Request
from fastapi import status
from fastapi.responses import JSONResponse
from pydantic import BaseModel
from sqlalchemy.orm import Session

from zerg.auth.client_ip import get_client_ip
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.managed_phase_contract import working_raw_phases
from zerg.metrics import managed_turn_wait_seconds
from zerg.metrics import managed_turn_wait_total
from zerg.models.device_token import DeviceToken
from zerg.models.user import User
from zerg.provider_contract.session_execution_home import ManagedSessionTransport
from zerg.provider_contract.session_execution_home import SessionExecutionHome
from zerg.services.input_failure_copy import INPUT_FAILED_STATUS
from zerg.services.input_failure_copy import INPUT_OUTCOME_UNKNOWN_STATUS
from zerg.services.managed_local_control import ManagedLocalTerminalResult
from zerg.services.managed_local_control import await_managed_local_hook_phase_update
from zerg.services.managed_local_control import await_managed_local_turn_terminal
from zerg.services.managed_local_control import get_managed_local_control_status_for_phase
from zerg.services.managed_local_event_polling import MANAGED_LOCAL_POLL_INTERVAL_SECS
from zerg.services.session_input_links import dispatched_event_id
from zerg.services.session_kernel_projection import project_session_kernel_fields
from zerg.services.session_kernel_projection import session_lock_scope_id
from zerg.services.session_locks import session_lock_manager
from zerg.services.session_turns import SESSION_TURN_ERROR_SEND_FAILED
from zerg.services.session_turns import execute_session_turn_write
from zerg.services.session_turns import mark_session_turn_active
from zerg.services.session_turns import mark_session_turn_terminal
from zerg.utils.time import normalize_utc

logger = logging.getLogger(__name__)
_audit_logger = logging.getLogger("zerg.audit")

_CURRENT_SESSION_HEADER = "X-Longhouse-Session-Id"
MANAGED_LOCAL_LOCK_RELEASE_TIMEOUT_SECS = 300.0
# A slash command whose provider cannot say whether it opened a model turn
# (typed into a terminal): once the session has stayed idle this long after the
# command, it did its work without the model and the session is free.
SLASH_COMMAND_IDLE_GRACE_SECS = 6.0
MANAGED_LOCAL_POST_TERMINAL_SYNC_GRACE_SECS = 10.0
MANAGED_LOCAL_POST_DURABLE_TERMINAL_GRACE_SECS = 0.5
MANAGED_LOCAL_TURN_ARCHIVE_ACK_TIMEOUT_SECS = 0.25
_MANAGED_LOCAL_ACTIVE_PHASES = working_raw_phases()
_MANAGED_LOCAL_TERMINAL_PHASES = frozenset({"idle", "needs_user", "blocked"})
_MANAGED_LOCAL_TURN_TIMEOUT_MESSAGE = "".join(
    [
        "Message was sent to the managed local session, but Longhouse ",
        "did not observe a completed turn yet.",
    ]
)
_MANAGED_LOCAL_SYNC_PENDING_NOTE = "".join(
    [
        "Managed-local turn completed, but the transcript is still syncing ",
        "to Longhouse.",
    ]
)


# ---------------------------------------------------------------------------
# SSE Event Types
# ---------------------------------------------------------------------------


@dataclass
class SSEEvent:
    """Server-sent event."""

    event: str
    data: str

    def encode(self) -> str:
        """Encode as SSE format."""
        return f"event: {self.event}\ndata: {self.data}\n\n"


# ---------------------------------------------------------------------------
# Response models (shared between impl and router)
# ---------------------------------------------------------------------------


class SessionLockInfo(BaseModel):
    """Information about a session lock."""

    locked: bool
    holder: str | None = None
    time_remaining_seconds: float | None = None
    fork_available: bool = False


class ManagedLocalSessionLaunchResponse(BaseModel):
    """Response after successfully starting a managed local session."""

    session_id: str
    run_id: str
    provider: str
    provider_session_id: str | None = None
    execution_home: SessionExecutionHome
    managed_transport: ManagedSessionTransport
    device_id: str
    managed_session_name: str
    attach_command: str
    permission_mode: str = "provider_local"
    # Session-scoped hook token, only present for remote_approve launches. The CLI
    # exports it as LONGHOUSE_HOOK_TOKEN so the permission gate authenticates as
    # this session (the permission-gate endpoints reject durable device tokens).
    hook_token: str | None = None
    # Session-scoped sender authority passed only to the coordination adapter.
    coordination_token: str | None = None


# ---------------------------------------------------------------------------
# Private helpers
# ---------------------------------------------------------------------------


def _get_settings():
    # Imported lazily: settings must never be read at module import time.
    from zerg.config import get_settings

    return get_settings()


def _stale_machine_token() -> HTTPException:
    return HTTPException(
        status_code=status.HTTP_401_UNAUTHORIZED,
        detail="Invalid or revoked device token",
    )


def _resolve_agents_owner_id(db: Session, device_token: DeviceToken | None) -> int:
    """Resolve the caller's owner id, or fail closed.

    A machine token (device or managed-session) carries its owner, and that is
    the only identity a machine request has. When the token names an owner who
    no longer exists the request has no identity at all: reject it. The old
    behaviour — falling back to the lowest-numbered user — silently promoted a
    stale token to whoever happened to be first in the table, so any read this
    value scopes would have been scoped on a guessed identity.

    The single-tenant derivation at the bottom is only reachable with auth
    disabled, where requests carry no identity by design and the host belongs
    to one local user. With auth on, no token means no identity.
    """
    owner_id = getattr(device_token, "owner_id", None)
    auth_disabled = _get_settings().auth_disabled
    if db is None:
        if owner_id is not None:
            # Owner-scoped catalog reads verify this id against an active user
            # and return "not found" when it no longer resolves, so a stale id
            # cannot widen a read here.
            return int(owner_id)
        if not auth_disabled:
            raise _stale_machine_token()
        from zerg.services.catalog_read_gateway import active_owner_id

        resolved = active_owner_id()
        if resolved is None:
            # A fresh AUTH_DISABLED single-user catalog has no user row yet.
            # Its bootstrap identity is always owner 1 (the same identity the
            # dev auth strategy exposes), so an empty local install must not
            # fail its first read. Authenticated requests never reach here.
            return 1
        return resolved
    if owner_id is not None:
        owner = db.query(User.id).filter(User.id == int(owner_id)).first()
        if owner is not None:
            return int(owner[0])
        logger.warning("Machine token owner_id=%s no longer resolves to a user; rejecting the request", owner_id)
        raise _stale_machine_token()

    if not auth_disabled:
        raise _stale_machine_token()
    owner = db.query(User.id).order_by(User.id.asc()).first()
    if owner is None:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="No Longhouse user is configured")
    return int(owner[0])


def _validate_managed_local_launch_response_contract(
    *,
    session_id: str,
    response: "ManagedLocalSessionLaunchResponse",
) -> None:
    sid = str(session_id or "").strip()
    provider = str(response.provider or "").strip()
    device_id = str(response.device_id or "").strip()
    attach_command = str(response.attach_command or "")
    transport = response.managed_transport
    if not sid or str(response.session_id) != sid:
        raise RuntimeError("Managed local launch response has mismatched session id")
    try:
        UUID(str(response.run_id))
    except (TypeError, ValueError) as exc:
        raise RuntimeError("Managed local launch response has invalid run id") from exc
    if not provider:
        raise RuntimeError("Managed local launch response is missing provider")
    if transport is None:
        raise RuntimeError("Managed local launch response is missing managed transport")
    if not device_id:
        raise RuntimeError("Managed local launch response is missing its device_id")

    if transport == ManagedSessionTransport.CLAUDE_CHANNEL_BRIDGE:
        provider_sid = str(response.provider_session_id or "").strip()
        if not provider_sid:
            raise RuntimeError("Claude managed local launch response is missing provider_session_id")
        if provider_sid == sid:
            raise RuntimeError("Claude managed local launch response has synthetic provider_session_id")
        if provider_sid not in attach_command:
            raise RuntimeError("Claude managed local launch response attach_command does not target provider_session_id")
        if "LONGHOUSE_PROVIDER_SESSION_ID" not in attach_command:
            raise RuntimeError("Claude managed local launch response attach_command is missing provider id env")
        return

    if transport == ManagedSessionTransport.CODEX_APP_SERVER:
        if "codex-bridge attach --session-id" not in attach_command or sid not in attach_command:
            raise RuntimeError("Codex managed local launch response is missing codex bridge attach command")
        return

    if transport == ManagedSessionTransport.OPENCODE_SERVER_BRIDGE:
        if "opencode-channel attach --session-id" not in attach_command or sid not in attach_command:
            raise RuntimeError("OpenCode managed local launch response is missing opencode channel attach command")
        return

    if transport == ManagedSessionTransport.ANTIGRAVITY_HOOK_INBOX:
        if attach_command:
            raise RuntimeError("Antigravity managed local launch response should not include an attach command")
        return

    if transport == ManagedSessionTransport.CURSOR_HELM:
        if "longhouse cursor --resume-session" not in attach_command or sid not in attach_command:
            raise RuntimeError("Cursor Helm managed local launch response is missing native resume command")
        return

    if transport == ManagedSessionTransport.PI_HELM_CHANNEL:
        if not response.provider_session_id:
            raise RuntimeError("Pi Helm launch response is missing native session identity")
        if "longhouse pi --resume-session" not in attach_command or sid not in attach_command:
            raise RuntimeError("Pi Helm launch response is missing native cold-resume command")
        return

    if transport == ManagedSessionTransport.OMP_HELM_CHANNEL:
        if "longhouse omp --resume-session" not in attach_command or sid not in attach_command:
            raise RuntimeError("OMP Helm launch response is missing native cold-resume command")
        return

    raise RuntimeError(f"Unsupported managed local launch response transport: {transport}")


def _managed_local_launch_response(db: Session, result, *, owner_id: int | None = None) -> ManagedLocalSessionLaunchResponse:
    from zerg.services.directed_input_envelope import provider_supports_coordination_tools
    from zerg.services.managed_local_launcher import managed_local_run_id_for_session

    session = result.session
    kernel_projection = project_session_kernel_fields(db, session)
    capabilities = kernel_projection.capabilities
    # The kernel projection is the truth: a launch response is only valid if
    # the kernel rows actually grant managed control. ``execution_home`` /
    # ``managed_transport`` columns are no longer authoritative.
    if not (capabilities.live_control_available or capabilities.host_reattach_available):
        raise RuntimeError("Managed local launch response requires a kernel-managed session")
    if capabilities.managed_transport is None:
        raise RuntimeError("Managed local launch response is missing managed transport metadata")
    control_projection = kernel_projection.control
    permission_mode = str(getattr(session, "permission_mode", "") or "provider_local").strip() or "provider_local"
    # Mint a session-scoped hook token for EVERY managed launch. The engine
    # exports it to the provider in place of the durable device token, which
    # authorizes the whole owner account and is inherited by every grandchild
    # the provider spawns. remote_approve additionally needs it so the
    # permission gate can authenticate as this exact session (the gate
    # endpoints reject durable device tokens).
    hook_token: str | None = None
    coordination_token: str | None = None
    if owner_id is not None:
        from zerg.auth.managed_session_tokens import MANAGED_SESSION_SCOPE_COORDINATION
        from zerg.auth.managed_session_tokens import MANAGED_SESSION_SCOPE_HOOK
        from zerg.auth.managed_session_tokens import issue_managed_session_token

        if provider_supports_coordination_tools(session.provider):
            coordination_token = issue_managed_session_token(
                owner_id=owner_id,
                session_id=str(session.id),
                project=getattr(session, "project", None),
                device_id=getattr(session, "device_id", None),
                scope=MANAGED_SESSION_SCOPE_COORDINATION,
            )
        hook_token = issue_managed_session_token(
            owner_id=owner_id,
            session_id=str(session.id),
            project=getattr(session, "project", None),
            device_id=getattr(session, "device_id", None),
            scope=MANAGED_SESSION_SCOPE_HOOK,
        )
    response = ManagedLocalSessionLaunchResponse(
        session_id=str(session.id),
        run_id=str(managed_local_run_id_for_session(session.id)),
        provider=session.provider or "claude",
        provider_session_id=kernel_projection.provider_session_id,
        execution_home=capabilities.execution_home,
        managed_transport=capabilities.managed_transport,
        device_id=control_projection.device_id or "",
        managed_session_name=control_projection.managed_session_name or "",
        attach_command=result.attach_command,
        permission_mode=permission_mode,
        hook_token=hook_token,
        coordination_token=coordination_token,
    )
    _validate_managed_local_launch_response_contract(
        session_id=str(session.id),
        response=response,
    )
    return response


def _managed_local_launch_response_from_plan(
    plan,
    *,
    run_id: str,
    owner_id: int | None = None,
) -> ManagedLocalSessionLaunchResponse:
    """Build a managed-local launch response before archive projection exists."""

    from zerg.services.directed_input_envelope import provider_supports_coordination_tools

    hook_token: str | None = None
    coordination_token: str | None = None
    if owner_id is not None:
        from zerg.auth.managed_session_tokens import MANAGED_SESSION_SCOPE_COORDINATION
        from zerg.auth.managed_session_tokens import MANAGED_SESSION_SCOPE_HOOK
        from zerg.auth.managed_session_tokens import issue_managed_session_token

        if provider_supports_coordination_tools(plan.provider):
            coordination_token = issue_managed_session_token(
                owner_id=owner_id,
                session_id=str(plan.session_id),
                project=plan.project,
                device_id=plan.device_id,
                scope=MANAGED_SESSION_SCOPE_COORDINATION,
            )
        hook_token = issue_managed_session_token(
            owner_id=owner_id,
            session_id=str(plan.session_id),
            project=plan.project,
            device_id=plan.device_id,
            scope=MANAGED_SESSION_SCOPE_HOOK,
        )
    response = ManagedLocalSessionLaunchResponse(
        session_id=str(plan.session_id),
        run_id=run_id,
        provider=plan.provider,
        provider_session_id=plan.provider_session_id,
        execution_home=SessionExecutionHome.MANAGED_LOCAL,
        managed_transport=ManagedSessionTransport(plan.managed_transport),
        device_id=plan.device_id,
        managed_session_name=plan.managed_session_name,
        attach_command=plan.attach_command,
        permission_mode=plan.permission_mode,
        hook_token=hook_token,
        coordination_token=coordination_token,
    )
    _validate_managed_local_launch_response_contract(
        session_id=str(plan.session_id),
        response=response,
    )
    return response


def _live_store_session_belongs_to_owner(db: Session, *, session_id: str, owner_id: int) -> bool:
    """Owner binding for a session read straight off the live store.

    Reuses catalogd's own resolution rather than restating it, so the direct-DB
    path and the catalogd RPC path agree on what "owned" means, including that
    an unbound session belongs to nobody.
    """
    from zerg.catalogd.constants import session_explicitly_belongs_to_owner

    try:
        return bool(
            session_explicitly_belongs_to_owner(
                db.connection(),
                session_id=session_id,
                owner_id=int(owner_id),
            )
        )
    except Exception:
        logger.warning("Live-store owner check failed for session %s; refusing control", session_id, exc_info=True)
        return False


def _load_session_for_continuation(db: Session, session_id: str, *, owner_id: int):
    """Load one session's control facts, scoped to the caller.

    ``owner_id`` is mandatory. Every branch below has to prove the session is
    bound to that owner before returning it, and a session the caller does not
    own is reported exactly like one that does not exist (404) so these routes
    cannot be used to enumerate session ids on a shared Runtime Host.

    Callers must authorize before calling this — the 404 here is an ownership
    boundary, not an authentication one.
    """
    try:
        source_session_uuid = UUID(session_id)
    except ValueError as exc:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail=f"Invalid session id: {session_id}",
        ) from exc

    if owner_id is None:
        # No resolved caller identity means no scoped read is possible.
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Session control requires a resolved owner",
        )
    owner_id = int(owner_id)

    if db is None:
        from zerg.services.catalog_read_gateway import CatalogReadError
        from zerg.services.live_control_catalog import load_live_control_session_snapshot

        # catalogd fails closed unless a durable row binds this session to owner_id.
        # A catalog that could not answer is not the same as a session that does
        # not exist; the 404 below is only for the latter.
        try:
            source_session = load_live_control_session_snapshot(source_session_uuid, owner_id=owner_id)
        except CatalogReadError as exc:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": exc.code, "message": exc.message},
            ) from exc
    else:
        from zerg.services.live_control_catalog import load_live_control_session

        source_session = load_live_control_session(db, source_session_uuid)
        if source_session is not None and not _live_store_session_belongs_to_owner(
            db, session_id=str(source_session_uuid), owner_id=owner_id
        ):
            source_session = None
    if not source_session:
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Session {session_id} not found",
        )
    return source_session


def _assert_catalog_facts_owner(source_session, *, owner_id: int | None) -> None:
    """Reject a facts snapshot that is bound to somebody other than the caller.

    The primary ownership gate is ``_load_session_for_continuation``, which
    resolves the binding the same way catalogd does. This is the second check
    on the pair actually being acted on, so a snapshot obtained elsewhere can
    never be carried into a capability decision for the wrong owner.

    ``facts["owner_id"]`` is assembled from the live/storage session rows and
    the Console create outbox; a freshly launched Helm session is bound only by
    its launch attempt and so legitimately reports ``None`` here for a moment.
    That case is covered by the load-time check and is not treated as a
    mismatch — an owner that is present and different always is.
    """
    facts = getattr(source_session, "catalog_facts", None) or {}
    bound_owner = facts.get("owner_id")
    if bound_owner is None:
        return
    if owner_id is None or int(bound_owner) != int(owner_id):
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Session {getattr(source_session, 'id', 'unknown')} not found",
        )


def _assert_live_session_send_available(
    db: Session,
    source_session,
    *,
    owner_id: int | None = None,
) -> None:
    _assert_live_session_action_available(db, source_session, action="send", owner_id=owner_id)


def _assert_live_session_action_available(
    db: Session,
    source_session,
    *,
    action: str,
    owner_id: int | None = None,
) -> None:
    if getattr(source_session, "catalog_facts", None) is not None:
        from zerg.services.live_control_catalog import live_control_session_capability_available
        from zerg.services.live_control_catalog import live_session_input_block_reason

        _assert_catalog_facts_owner(source_session, owner_id=owner_id)
        block_reason = live_session_input_block_reason(db, source_session)
        if block_reason is not None:
            raise HTTPException(
                status_code=status.HTTP_409_CONFLICT,
                detail={
                    "error_code": block_reason,
                    "message": "This session is closed." if block_reason == "session_closed" else "This run has ended.",
                },
            )
        if live_control_session_capability_available(source_session, capability=action):
            return
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail="This session does not have a live Longhouse control channel.",
        )
    from zerg.services.live_control_catalog import live_control_capability_available
    from zerg.services.live_control_catalog import live_session_input_block_reason

    block_reason = live_session_input_block_reason(db, source_session)
    if block_reason is not None:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={
                "error_code": block_reason,
                "message": "This session is closed." if block_reason == "session_closed" else "This run has ended.",
            },
        )

    if live_control_capability_available(db, session_id=source_session.id, capability=action):
        return
    raise HTTPException(
        status_code=status.HTTP_409_CONFLICT,
        detail="This session does not have a live Longhouse control channel.",
    )


def _parse_current_session_header(request: Request) -> UUID | None:
    raw = str(request.headers.get(_CURRENT_SESSION_HEADER, "") or "").strip()
    if not raw:
        return None
    try:
        return UUID(raw)
    except ValueError as exc:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail=f"{_CURRENT_SESSION_HEADER} must be a valid UUID",
        ) from exc


def _authorize_live_send(
    *,
    request: Request,
    device_token: DeviceToken | None,
    auth_disabled: bool,
) -> None:
    # Accept an optional current-session hint for consistency with other machine
    # surfaces, but live send authorization itself only needs a valid device token.
    # Steering is deliberately not limited to the token's own machine: owner
    # automation running elsewhere (scheduled jobs, `longhouse-server continue`)
    # steers sessions with its device token. Answering prompts is limited
    # (`require_session_on_own_device`).
    _parse_current_session_header(request)

    if device_token is None and not auth_disabled:
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Machine live send requires a device token",
        )
    if device_token is not None:
        # One audit line per remote input: which machine credential, from where.
        # The access log already carries the token id and address; this adds the
        # device name and the owner so "who steered what" reads from one line.
        _audit_logger.warning(
            "remote_input device_id=%s token_id=%s owner_id=%s ip=%s %s %s",
            str(getattr(device_token, "device_id", "") or "-"),
            str(getattr(device_token, "id", "") or "-"),
            getattr(device_token, "owner_id", "-"),
            get_client_ip(request),
            request.method,
            request.url.path,
            extra={"tag": "audit", "audit_event": "remote_input"},
        )


async def _build_managed_local_chat_response(
    *,
    source_session,
    owner_id: int,
    message: str,
    request_id: str,
    lock_scope_id: str,
    db: Session,
    session_input_id: int | None = None,
    attachments: list[dict] | None = None,
    wait_claimed_secs: float | None = None,
    rpc_timeout_secs: int | None = None,
) -> JSONResponse:
    """Dispatch text to a managed-local session and return a fast ack.

    The response appears in the timeline via the normal engine shipping path +
    the session workspace SSE stream (Step 1).  No inline streaming, no
    polling, no force-ship.
    """
    return await _dispatch_managed_local_text(
        source_session=source_session,
        owner_id=owner_id,
        message=message,
        request_id=request_id,
        lock_scope_id=lock_scope_id,
        db=db,
        session_input_id=session_input_id,
        attachments=attachments,
        wait_claimed_secs=wait_claimed_secs,
        rpc_timeout_secs=rpc_timeout_secs,
    )


async def _release_managed_local_lock_after_terminal(
    *,
    lock_scope_id: str,
    request_id: str,
    session_id: UUID,
    provider: str,
    db_bind,
    after_observation_id: int,
) -> None:
    wait_started = time.monotonic()
    wait_started_at = datetime.now(timezone.utc)
    try:
        terminal_result = await await_managed_local_turn_terminal(
            db_bind=db_bind,
            session_id=session_id,
            after_observation_id=after_observation_id,
            timeout_secs=MANAGED_LOCAL_LOCK_RELEASE_TIMEOUT_SECS,
        )
    except Exception:
        wait_seconds = max(0.0, time.monotonic() - wait_started)
        managed_turn_wait_total.labels(provider=provider, milestone="terminal", outcome="error").inc()
        managed_turn_wait_seconds.labels(provider=provider, milestone="terminal", outcome="error").observe(wait_seconds)
        logger.warning(
            "[%s] Managed-local lock watcher crashed for %s",
            request_id,
            session_id,
            exc_info=True,
        )
        return

    if terminal_result is None:
        terminal_result = _runtime_terminal_result_after(
            db_bind=db_bind,
            session_id=session_id,
            after=wait_started_at,
        )
        if terminal_result is not None:
            logger.info(
                "[%s] Managed-local lock watcher recovered terminal phase %s for %s from runtime state",
                request_id,
                terminal_result.phase,
                session_id,
            )

    if terminal_result is None:
        wait_seconds = max(0.0, time.monotonic() - wait_started)
        managed_turn_wait_total.labels(provider=provider, milestone="terminal", outcome="timeout").inc()
        managed_turn_wait_seconds.labels(provider=provider, milestone="terminal", outcome="timeout").observe(wait_seconds)
        logger.warning(
            "[%s] Managed-local lock watcher timed out for %s; leaving TTL lock in place",
            request_id,
            session_id,
        )
        return

    wait_seconds = max(0.0, time.monotonic() - wait_started)
    managed_turn_wait_total.labels(provider=provider, milestone="terminal", outcome="observed").inc()
    managed_turn_wait_seconds.labels(provider=provider, milestone="terminal", outcome="observed").observe(wait_seconds)

    try:
        updated_session_turn = await execute_session_turn_write(
            db_bind=db_bind,
            label="session-turn-terminal",
            fn=lambda turn_db: mark_session_turn_terminal(
                turn_db,
                session_id=session_id,
                request_id=request_id,
                phase=terminal_result.phase,
                terminal_at=terminal_result.occurred_at,
            ),
        )
        if not updated_session_turn:
            logger.warning(
                "[%s] Managed-local terminal watcher saw %s for %s but canonical turn update did not apply",
                request_id,
                terminal_result.phase,
                session_id,
            )
    except Exception:
        logger.warning(
            "[%s] Managed-local terminal watcher failed to persist terminal state for %s",
            request_id,
            session_id,
            exc_info=True,
        )

    try:
        from zerg.services.session_inputs import mark_delivery_attempt_completed

        await execute_session_turn_write(
            db_bind=db_bind,
            label="session-input-attempt-completed",
            fn=lambda attempt_db: mark_delivery_attempt_completed(
                attempt_db,
                session_id=session_id,
                request_id=request_id,
                completed_at=terminal_result.occurred_at,
            ),
        )
    except Exception:
        logger.warning(
            "[%s] Managed-local terminal watcher failed to mark delivery attempt completed for %s",
            request_id,
            session_id,
            exc_info=True,
        )

    released = await session_lock_manager.release(lock_scope_id, request_id)
    logger.info(
        "[%s] Managed-local session reached terminal phase %s; lock release=%s",
        request_id,
        terminal_result.phase,
        released,
    )

    # Drain the oldest queued SessionInput, if any. Runs in a fresh DB
    # session bound to the same engine; reacquires the session lock via
    # the normal send path so a racing user send can't double-dispatch.
    try:
        from zerg.services.session_input_queue import wake_session_input_queue

        await wake_session_input_queue(
            db_bind=db_bind,
            session_id=session_id,
            reason="turn_terminal",
            lock_scope_id=lock_scope_id,
        )
    except Exception:
        logger.exception(
            "[%s] Drain of queued SessionInput failed for %s (non-fatal)",
            request_id,
            session_id,
        )


def _latest_runtime_observed_at(*candidates: object, fallback: object = None) -> datetime | None:
    """Newest runtime timestamp across phase_started_at and last_runtime_signal_at."""
    parsed: list[datetime] = []
    for value in candidates:
        if isinstance(value, str) and value:
            try:
                value = datetime.fromisoformat(value)
            except ValueError:
                continue
        if isinstance(value, datetime):
            normalized = normalize_utc(value)
            if normalized is not None:
                parsed.append(normalized)
    if parsed:
        return max(parsed)
    if isinstance(fallback, str) and fallback:
        try:
            fallback = datetime.fromisoformat(fallback)
        except ValueError:
            return None
    return normalize_utc(fallback) if isinstance(fallback, datetime) else None


def _runtime_terminal_result_after(*, db_bind, session_id: UUID, after: datetime) -> ManagedLocalTerminalResult | None:
    """Recover lock release from fresh runtime state when observation polling misses idle.

    The bridge/runtime reducer is an independent live truth lane. If it has
    observed a terminal-ish phase after the send watcher started, do not leave
    queued inputs waiting for an unrelated future runtime event.
    """
    from sqlalchemy.orm import sessionmaker

    Session = sessionmaker(bind=db_bind, expire_on_commit=False)
    db = Session()
    try:
        from zerg.services.session_runtime import load_runtime_state_map

        state = load_runtime_state_map(db, [session_id]).get(str(session_id))
        if state is None:
            return None
        freshness_expires_at = normalize_utc(getattr(state, "freshness_expires_at", None))
        if freshness_expires_at is not None and freshness_expires_at <= datetime.now(timezone.utc):
            return None
        phase = str(getattr(state, "phase", "") or "").strip()
        if not phase or phase not in _MANAGED_LOCAL_TERMINAL_PHASES:
            return None
        observed_at = _latest_runtime_observed_at(
            getattr(state, "phase_started_at", None),
            getattr(state, "last_runtime_signal_at", None),
            fallback=getattr(state, "updated_at", None),
        )
        after_utc = normalize_utc(after) or after
        if observed_at is None or observed_at < after_utc:
            return None
        return ManagedLocalTerminalResult(
            phase=phase,
            control_status=get_managed_local_control_status_for_phase(phase),
            observation_id=0,
            occurred_at=observed_at,
        )
    finally:
        db.close()


async def _observe_managed_local_turn_active_phase(
    *,
    request_id: str,
    session_id: UUID,
    provider: str,
    db_bind,
    after_observation_id: int,
) -> None:
    wait_started = time.monotonic()
    try:
        active_update = await await_managed_local_hook_phase_update(
            db_bind=db_bind,
            session_id=session_id,
            after_observation_id=after_observation_id,
            phases=set(_MANAGED_LOCAL_ACTIVE_PHASES),
            timeout_secs=MANAGED_LOCAL_LOCK_RELEASE_TIMEOUT_SECS,
            poll_interval_secs=MANAGED_LOCAL_POLL_INTERVAL_SECS,
        )
    except Exception:
        wait_seconds = max(0.0, time.monotonic() - wait_started)
        managed_turn_wait_total.labels(provider=provider, milestone="active", outcome="error").inc()
        managed_turn_wait_seconds.labels(provider=provider, milestone="active", outcome="error").observe(wait_seconds)
        logger.warning(
            "[%s] Managed-local active watcher crashed for %s",
            request_id,
            session_id,
            exc_info=True,
        )
        return

    if active_update is None:
        wait_seconds = max(0.0, time.monotonic() - wait_started)
        managed_turn_wait_total.labels(provider=provider, milestone="active", outcome="timeout").inc()
        managed_turn_wait_seconds.labels(provider=provider, milestone="active", outcome="timeout").observe(wait_seconds)
        return

    wait_seconds = max(0.0, time.monotonic() - wait_started)
    managed_turn_wait_total.labels(provider=provider, milestone="active", outcome="observed").inc()
    managed_turn_wait_seconds.labels(provider=provider, milestone="active", outcome="observed").observe(wait_seconds)
    try:
        updated = await execute_session_turn_write(
            db_bind=db_bind,
            label="session-turn-active",
            fn=lambda turn_db: mark_session_turn_active(
                turn_db,
                session_id=session_id,
                request_id=request_id,
                observed_at=active_update.occurred_at,
            ),
        )
        if not updated:
            logger.debug(
                "[%s] Managed-local active watcher saw %s for %s but no canonical update was needed",
                request_id,
                active_update.phase,
                session_id,
            )
    except Exception:
        logger.warning(
            "[%s] Managed-local active watcher failed to persist active phase for %s",
            request_id,
            session_id,
            exc_info=True,
        )


async def _release_catalog_lock_after_terminal(
    *,
    session_id: UUID,
    lock_scope_id: str,
    request_id: str,
    dispatched_at: datetime,
    idle_grace_secs: float | None = None,
) -> None:
    """Release a hot control lock from live runtime truth, never cold rows.

    ``idle_grace_secs``: for a slash command that may or may not open a turn,
    also release once the session has shown no active phase for that long.
    """

    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        await session_lock_manager.release(lock_scope_id, request_id)
        return
    loop_start = asyncio.get_running_loop().time()
    deadline = loop_start + MANAGED_LOCAL_LOCK_RELEASE_TIMEOUT_SECS
    went_active = False
    while asyncio.get_running_loop().time() < deadline:
        try:
            snapshot = await catalogd.call(
                "session.read.v2",
                {"session_id": str(session_id)},
                timeout_seconds=1.0,
            )
        except Exception as exc:
            # A busy catalog ("catalog read lane is full") answers with a remote
            # error, not an outage. Any failed poll is retried until the
            # deadline above; letting one escape left the turn-start lock held for
            # its whole 300 s TTL and parked every later input (2026-11-06).
            if not isinstance(exc, (CatalogUnavailable, CatalogRemoteError)):
                logger.warning("turn-start lock watcher poll failed for %s", session_id, exc_info=True)
            await asyncio.sleep(MANAGED_LOCAL_POLL_INTERVAL_SECS)
            continue
        facts = snapshot.get("facts")
        state = facts.get("runtime") if isinstance(facts, dict) else None
        if isinstance(state, dict):
            observed_at = _latest_runtime_observed_at(
                state.get("phase_started_at"),
                state.get("last_runtime_signal_at"),
                fallback=state.get("updated_at"),
            )
            phase = str(state.get("phase") or "").strip()
            terminal = str(state.get("terminal_state") or "").strip()
            if phase in _MANAGED_LOCAL_ACTIVE_PHASES and observed_at is not None and observed_at >= dispatched_at:
                went_active = True
            quiet_command = (
                idle_grace_secs is not None
                and not went_active
                and phase in _MANAGED_LOCAL_TERMINAL_PHASES
                and asyncio.get_running_loop().time() - loop_start >= idle_grace_secs
            )
            if quiet_command or (
                observed_at is not None and observed_at >= dispatched_at and (phase in _MANAGED_LOCAL_TERMINAL_PHASES or terminal)
            ):
                released = await session_lock_manager.release(lock_scope_id, request_id)
                if released:
                    from zerg.services.live_control_catalog import wake_next_live_catalog_input

                    await wake_next_live_catalog_input(session_id)
                return
        await asyncio.sleep(MANAGED_LOCAL_POLL_INTERVAL_SECS)
    released = await session_lock_manager.release(lock_scope_id, request_id)
    if released:
        from zerg.services.live_control_catalog import wake_next_live_catalog_input

        await wake_next_live_catalog_input(session_id)


def dispatch_command_turn(data: dict | None) -> bool | None:
    """For a slash command's send result: True/False when the provider said
    whether it opened a model turn, None when it could not tell or the input
    was not a command."""

    if not isinstance(data, dict) or not data.get("command"):
        return None
    value = data.get("turn_started")
    return value if isinstance(value, bool) else None


def dispatch_is_command(data: dict | None) -> bool:
    return isinstance(data, dict) and bool(data.get("command"))


def dispatch_started_no_turn(data: dict | None) -> bool:
    """True when the provider ran a slash command that started no model turn.

    The engine marks a command's send result with ``command`` and
    ``turn_started`` (engine/src/slash_input.rs). Such a command (``/model x``,
    ``/rename``) never reaches a turn end, so waiting for one would hold the
    session's turn-start lock for its whole TTL and park every later input.
    """

    return isinstance(data, dict) and bool(data.get("command")) and data.get("turn_started") is False


async def _release_catalog_lock_now(*, session_id: UUID, lock_scope_id: str, request_id: str) -> None:
    released = await session_lock_manager.release(lock_scope_id, request_id)
    if released:
        from zerg.services.live_control_catalog import wake_next_live_catalog_input

        await wake_next_live_catalog_input(session_id)


def schedule_release_after_send(
    data: dict | None,
    *,
    session_id: UUID,
    lock_scope_id: str,
    request_id: str,
    dispatched_at: datetime,
) -> None:
    """Free the session's turn-start lock after a delivered send, by what it started.

    A message opens a turn: the lock is released when that turn ends. A slash
    command says whether it opened one (``turn_started``); one that did not is
    released now, and one that could not tell is released once the session
    stays idle for a short grace. Every send path ends here, so a command never
    holds the lock waiting for a turn end that will not come.
    """

    if dispatch_is_command(data):
        logger.info(
            "[%s] slash command /%s sent to %s: turn_started=%s",
            request_id,
            (data or {}).get("command"),
            session_id,
            (data or {}).get("turn_started", "unknown"),
        )
    _schedule_catalog_lock_release(
        session_id=session_id,
        lock_scope_id=lock_scope_id,
        request_id=request_id,
        dispatched_at=dispatched_at,
        turn_started=not dispatch_started_no_turn(data),
        command=dispatch_command_turn(data) is None and dispatch_is_command(data),
    )


def _schedule_catalog_lock_release(
    *,
    session_id: UUID,
    lock_scope_id: str,
    request_id: str,
    dispatched_at: datetime,
    turn_started: bool = True,
    command: bool = False,
) -> None:
    if turn_started:
        coroutine = _release_catalog_lock_after_terminal(
            session_id=session_id,
            lock_scope_id=lock_scope_id,
            request_id=request_id,
            dispatched_at=dispatched_at,
            idle_grace_secs=SLASH_COMMAND_IDLE_GRACE_SECS if command else None,
        )
    else:
        coroutine = _release_catalog_lock_now(session_id=session_id, lock_scope_id=lock_scope_id, request_id=request_id)
    task = asyncio.create_task(coroutine)

    def _log_failure(done: asyncio.Task[None]) -> None:
        try:
            done.result()
        except asyncio.CancelledError:
            return
        except Exception:
            logger.exception("[%s] Catalog lock watcher failed for %s", request_id, session_id)

    task.add_done_callback(_log_failure)


async def _dispatch_catalog_managed_text(
    *,
    source_session,
    owner_id: int,
    message: str,
    request_id: str,
    lock_scope_id: str,
    db: Session,
    attachments: list[dict] | None,
    wait_claimed_secs: float | None = None,
    rpc_timeout_secs: int | None = None,
) -> JSONResponse:
    """Dispatch from live identity and return without archive turn/event ACKs."""

    from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_COMMAND_SEND_TEXT
    from zerg.services.managed_control_dispatcher import dispatch_managed_control_command

    payload: dict[str, object] = {"text": message}
    if wait_claimed_secs is not None:
        payload["wait_claimed_secs"] = float(wait_claimed_secs)
    if attachments:
        from zerg.services.input_attachments_support import attachments_supported

        if not attachments_supported(source_session.provider, "helm"):
            await session_lock_manager.release(lock_scope_id, request_id)
            raise HTTPException(status_code=400, detail="This session's provider does not accept image attachments")
        payload["attachments"] = list(attachments)
    dispatched_at = datetime.now(timezone.utc)
    result = await dispatch_managed_control_command(
        db=db,
        owner_id=owner_id,
        session=source_session,
        timeout_secs=int(rpc_timeout_secs) if rpc_timeout_secs is not None else 15,
        command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
        payload=payload,
        request_id=request_id,
        run_id=None,
    )
    data = dict(result.data or {})
    exit_code = int(data.get("exit_code", 1)) if result.ok else 1
    if not result.ok or exit_code != 0:
        await session_lock_manager.release(lock_scope_id, request_id)
        detail = str(result.error or data.get("stderr") or data.get("stdout") or "Managed control dispatch failed")
        if result.failure_reason in {"turn_active", "input_not_claimed"}:
            # Nothing reached the model: durable callers requeue on this code,
            # while legacy `/send-live` reports an explicit 409.
            return JSONResponse(
                status_code=status.HTTP_409_CONFLICT,
                content={
                    "accepted": False,
                    "error": (
                        "The session is mid-turn, so nothing was sent; send again when the turn ends or queue it."
                        if result.failure_reason == "turn_active"
                        else detail
                    ),
                    "error_code": result.failure_reason,
                    "session_id": str(source_session.id),
                    "request_id": request_id,
                },
            )
        unknown = result.failure_reason == "indeterminate"
        error_code = "delivery_unknown" if unknown else SESSION_TURN_ERROR_SEND_FAILED
        return JSONResponse(
            status_code=INPUT_OUTCOME_UNKNOWN_STATUS if unknown else INPUT_FAILED_STATUS,
            content={
                "accepted": False,
                "error": detail,
                "error_code": error_code,
                "session_id": str(source_session.id),
                "request_id": request_id,
            },
        )
    schedule_release_after_send(
        data,
        session_id=source_session.id,
        lock_scope_id=lock_scope_id,
        request_id=request_id,
        dispatched_at=dispatched_at,
    )
    content: dict[str, object] = {
        "accepted": True,
        "session_id": str(source_session.id),
        "request_id": request_id,
        "verification": "live_control_ack",
    }
    event_id = dispatched_event_id(data)
    if event_id is not None:
        content["transcript_event_id"] = event_id
    if data.get("command"):
        content["command"] = str(data["command"])
        content["turn_started"] = dispatch_command_turn(data)
    return JSONResponse(content=content)


async def _dispatch_managed_local_text(
    *,
    source_session,
    owner_id: int,
    message: str,
    request_id: str,
    lock_scope_id: str,
    db: Session,
    session_input_id: int | None = None,
    attachments: list[dict] | None = None,
    wait_claimed_secs: float | None = None,
    rpc_timeout_secs: int | None = None,
) -> JSONResponse:
    """Send text to a managed-local session and return acceptance status."""
    from zerg.services.runtime_admission import runtime_admission

    admitted, details = await runtime_admission().try_admit(path="/managed-control-dispatch")
    if not admitted:
        # The receipt was created before this final admission fence.  Nothing
        # reached the provider, so release the session lock and let the caller
        # retain a retryable receipt keyed by the same operation id.
        await session_lock_manager.release(lock_scope_id, request_id)
        return JSONResponse(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            content={
                "accepted": False,
                "error_code": details.get("code", "runtime_draining"),
                "error": details.get("message", "Runtime is restarting"),
                "request_id": request_id,
                "runtime_epoch": details.get("runtime_epoch"),
                "retryable": bool(details.get("retryable", True)),
            },
        )
    try:
        return await _dispatch_catalog_managed_text(
            source_session=source_session,
            owner_id=owner_id,
            message=message,
            request_id=request_id,
            lock_scope_id=lock_scope_id,
            db=db,
            attachments=attachments,
            wait_claimed_secs=wait_claimed_secs,
            rpc_timeout_secs=rpc_timeout_secs,
        )
    finally:
        await runtime_admission().release()


def _lock_scope_id_for_session(db: Session, session_id: str) -> str:
    try:
        session_uuid = UUID(session_id)
    except ValueError:
        return session_id
    return session_lock_scope_id(session_uuid)


async def _acquire_session_lock_or_raise(*, source_session, request_id: str) -> str:
    lock_scope_id = session_lock_scope_id(source_session.id)
    lock = await session_lock_manager.acquire(
        session_id=lock_scope_id,
        holder=request_id,
        ttl_seconds=300,
    )

    if lock:
        return lock_scope_id

    existing_lock = await session_lock_manager.get_lock_info(lock_scope_id)
    lock_info = SessionLockInfo(
        locked=True,
        holder=existing_lock.holder if existing_lock else None,
        time_remaining_seconds=existing_lock.time_remaining if existing_lock else None,
        fork_available=True,
    )
    raise HTTPException(
        status_code=status.HTTP_409_CONFLICT,
        detail={
            "error": "Session is currently in use",
            "code": "SESSION_LOCKED",
            "lock_info": lock_info.model_dump(),
        },
    )
