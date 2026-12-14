"""Session control router for managed-local live-send and launch.

Enables live interaction with managed-local CLI sessions launched through
Longhouse. Per-session locks prevent concurrent send collisions.
"""

from __future__ import annotations

import asyncio
import json
import logging
import time
import uuid
from contextlib import suppress
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from hashlib import blake2b
from typing import Any
from typing import Literal
from typing import cast
from uuid import UUID

from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import Query
from fastapi import Request
from fastapi import Response
from fastapi import status
from pydantic import BaseModel
from pydantic import Field
from pydantic import field_validator
from pydantic import model_validator
from sqlalchemy.exc import IntegrityError
from sqlalchemy.orm import Session

import zerg.database as database_module  # noqa: F401  # tests_lite monkeypatches session_chat.database_module
from zerg.auth.caller import Caller
from zerg.auth.caller import caller_principal
from zerg.auth.device_scope import require_session_on_own_device
from zerg.catalogd.client import CatalogUnavailable
from zerg.config import get_settings
from zerg.database import catalog_db_dependency
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.agents_auth import verify_agents_caller
from zerg.dependencies.browser_route_auth import get_current_browser_route_caller
from zerg.dependencies.request_db import no_request_db
from zerg.models.agents import SessionInput
from zerg.models.device_token import DeviceToken
from zerg.routers import agents_sessions as _sessions_router
from zerg.services.catalog_write_retry import finish_input_receipt
from zerg.services.console_sessions import create_empty_console_session
from zerg.services.console_turns import ConsoleTurnConflict
from zerg.services.console_turns import ConsoleTurnUnavailable
from zerg.services.console_turns import create_branch_with_first_turn
from zerg.services.console_turns import enqueue_catalog_console_turn
from zerg.services.console_turns import interrupt_console_turn
from zerg.services.input_attachments_support import attachments_supported
from zerg.services.input_failure_copy import INPUT_FAILED_STATUS
from zerg.services.input_failure_copy import INPUT_OUTCOME_UNKNOWN_STATUS
from zerg.services.input_failure_copy import input_failure_code
from zerg.services.input_failure_copy import input_failure_retryable
from zerg.services.input_failure_copy import input_failure_sentence
from zerg.services.live_archive_outbox import project_session_input_receipt_to_archive
from zerg.services.live_catalog_launch import resolve_console_effort
from zerg.services.live_control_catalog import ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS
from zerg.services.live_control_catalog import ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS
from zerg.services.live_control_catalog import RETRYABLE_SEND_PRECONDITIONS
from zerg.services.live_session_inputs import LiveInputReceiptSnapshot
from zerg.services.live_session_inputs import LiveInputReceiptUnavailable
from zerg.services.live_session_inputs import cancel_live_queued_receipt_catalog
from zerg.services.live_session_inputs import list_recent_live_input_receipts_catalog
from zerg.services.live_session_inputs import load_live_input_receipt_by_client_request
from zerg.services.live_session_inputs import record_live_input_receipt_best_effort
from zerg.services.live_session_inputs import withdraw_refused_steer_receipt_catalog
from zerg.services.machine_control_channel import capability_ready
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.machines_directory import note_provider_launched
from zerg.services.machines_directory import provider_not_ready_detail
from zerg.services.managed_local_control import ManagedLocalSendResult
from zerg.services.managed_local_control import answer_pause_request_on_managed_local_session
from zerg.services.managed_local_launcher import ManagedLocalLaunchError
from zerg.services.managed_local_launcher import ManagedLocalLaunchParams
from zerg.services.managed_local_launcher import build_managed_local_launch_plan
from zerg.services.managed_local_launcher import managed_local_run_id_for_session
from zerg.services.session_chat_impl import ManagedLocalSessionLaunchResponse
from zerg.services.session_chat_impl import SessionLockInfo
from zerg.services.session_chat_impl import _acquire_session_lock_or_raise
from zerg.services.session_chat_impl import _assert_live_session_action_available
from zerg.services.session_chat_impl import _assert_live_session_send_available
from zerg.services.session_chat_impl import _authorize_live_send
from zerg.services.session_chat_impl import _build_managed_local_chat_response
from zerg.services.session_chat_impl import _load_session_for_continuation
from zerg.services.session_chat_impl import _lock_scope_id_for_session
from zerg.services.session_chat_impl import _managed_local_launch_response_from_plan
from zerg.services.session_chat_impl import _resolve_agents_owner_id
from zerg.services.session_input_links import dispatched_event_id
from zerg.services.session_input_links import served_attachments
from zerg.services.session_input_uploads import InputUploads
from zerg.services.session_input_uploads import delete_input_uploads
from zerg.services.session_input_uploads import store_input_uploads
from zerg.services.session_input_uploads import stored_input_refs
from zerg.services.session_inputs import INPUT_INTENT_AUTO
from zerg.services.session_inputs import INPUT_INTENT_FOLLOW_UP
from zerg.services.session_inputs import INPUT_INTENT_STEER
from zerg.services.session_inputs import INPUT_STATUS_CANCELLED
from zerg.services.session_inputs import INPUT_STATUS_DELIVERED
from zerg.services.session_inputs import INPUT_STATUS_DELIVERING
from zerg.services.session_inputs import INPUT_STATUS_FAILED
from zerg.services.session_inputs import INPUT_STATUS_QUEUED
from zerg.services.session_inputs import MAX_QUEUED_PER_SESSION
from zerg.services.session_inputs import VALID_INTENTS
from zerg.services.session_inputs import InputConflictReason
from zerg.services.session_inputs import InputDisposition
from zerg.services.session_inputs import InputIntent
from zerg.services.session_inputs import InputOutcome
from zerg.services.session_inputs import InputStatus
from zerg.services.session_inputs import create_session_input
from zerg.services.session_inputs import retry_failed_input
from zerg.services.session_kernel_projection import session_lock_scope_id
from zerg.services.session_locks import session_lock_manager
from zerg.services.session_pause_requests import PENDING_STATUS as PAUSE_PENDING_STATUS
from zerg.services.session_pause_requests import REPLY_TRANSPORT_CLAUDE_PULL
from zerg.services.session_pause_requests import REPLY_TRANSPORT_CONSOLE_PUSH
from zerg.services.session_pause_requests import REPLY_TRANSPORT_CURSOR_POLL
from zerg.services.session_preferences import stamp_owner_input_soon
from zerg.services.session_views import SessionPauseRequestProjectionResponse

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/sessions", tags=["session-chat"])
agents_router = APIRouter(prefix="/agents/sessions", tags=["agents"])
_catalog_db_dependency = catalog_db_dependency()
_MANAGED_LOCAL_HOT_LAUNCH_LEASE_SECS = 300
# Route wait budget sits strictly inside RequestTimeoutMiddleware (15.0s) so an
# accepted receipt never loses its HTTP response to a generic 504 timeout while
# a shielded dispatch task finishes settling the receipt in the background.
INPUT_ROUTE_WAIT_BUDGET_SECS = 10.0
_INFLIGHT_INPUT_DISPATCH_TASKS: set[asyncio.Task[Any]] = set()


def _track_inflight_input_dispatch(task: asyncio.Task[Any]) -> None:
    _INFLIGHT_INPUT_DISPATCH_TASKS.add(task)

    def _finalize(done: asyncio.Task[Any]) -> None:
        _INFLIGHT_INPUT_DISPATCH_TASKS.discard(done)
        if done.cancelled():
            return
        with suppress(BaseException):
            # Retrieve any HTTPException or error when the route caller already
            # returned outcome="unknown" or disconnected, avoiding noisy
            # unhandled-task-exception warnings on GC.
            _ = done.exception()

    task.add_done_callback(_finalize)


# Selected once while routes are registered so FastAPI's dependency override
# machinery has a stable callable to key on.
_catalog_control_db_dependency = no_request_db


# ---------------------------------------------------------------------------
# Request / Response models
# ---------------------------------------------------------------------------


# User message text caps: 200,000 chars and 400 KiB UTF-8 so even multibyte
# pastes (CJK, box-drawing, emoji) stay safely under the 512 KiB Helm/OMP/Pi/
# Antigravity/Cursor transport frame ceiling (and Codex 1 MiB / catalogd 8 MiB).
SESSION_INPUT_MAX_CHARS = 200_000
SESSION_INPUT_MAX_UTF8_BYTES = 400 * 1024


def validate_session_input_utf8_size(value: str) -> str:
    """Enforce the UTF-8 byte ceiling that matches downstream engine frame caps."""

    if len(value.encode("utf-8")) > SESSION_INPUT_MAX_UTF8_BYTES:
        raise ValueError(f"Message exceeds {SESSION_INPUT_MAX_UTF8_BYTES // 1024} KiB UTF-8 limit")
    return value


class SessionMessageRequest(BaseModel):
    """Request to send one message into an explicit session interaction path."""

    message: str = Field(..., min_length=1, max_length=SESSION_INPUT_MAX_CHARS, description="User message")

    @field_validator("message")
    @classmethod
    def _validate_message_utf8_size(cls, value: str) -> str:
        return validate_session_input_utf8_size(value)


class ConsoleSessionCreateRequest(BaseModel):
    device_id: str = Field(..., min_length=1)
    provider: str = Field(..., min_length=1)
    cwd: str = Field(..., min_length=1)
    project: str | None = None
    display_name: str | None = None
    model: str | None = None
    effort: str | None = Field(
        default=None,
        description="Reasoning effort for the session (Claude: low, medium, high, xhigh, max). Omitted: the provider default.",
    )
    launch_surface: str = "web"
    session_id: UUID | None = None
    thread_id: UUID | None = None


class ConsoleSessionCreateResponse(BaseModel):
    session_id: str
    thread_id: str
    created: bool


class SessionBranchCreateRequest(BaseModel):
    message: str = Field(..., min_length=1)
    client_request_id: str = Field(..., min_length=1)
    display_name: str | None = None
    launch_surface: str = "web"


class SessionBranchCreateResponse(BaseModel):
    session_id: str
    thread_id: str
    turn_id: str
    run_id: str | None
    state: str
    created: bool


class SessionContinuationTargetItem(BaseModel):
    device_id: str
    machine_name: str
    online: bool
    is_origin: bool
    mechanism: Literal["in_place", "native_fork", "handoff_brief"]
    default_cwd: str
    workspaces: list[str] = Field(default_factory=list)
    provider_available: bool
    other_providers: list[str] = Field(default_factory=list)
    unavailable_reason: str | None = None


class SessionContinuationTargetsResponse(BaseModel):
    provider: str
    origin_device_id: str | None = None
    origin_machine_name: str | None = None
    targets: list[SessionContinuationTargetItem] = Field(default_factory=list)


class AgentHandoffPreview(BaseModel):
    text: str
    digest: str
    estimated_tokens: int


class SessionContinuationCreateRequest(BaseModel):
    target_provider: str | None = None
    handoff_digest: str | None = None
    target_device_id: str = Field(..., min_length=1)
    target_cwd: str | None = None
    message: str = Field(..., min_length=1)
    client_request_id: str = Field(..., min_length=1)
    model: str | None = None
    effort: str | None = None
    display_name: str | None = None
    launch_surface: str = "web"


class SessionContinuationCreateResponse(BaseModel):
    session_id: str
    thread_id: str
    turn_id: str
    run_id: str | None
    state: str
    created: bool
    mechanism: Literal["native_fork", "handoff_brief"]
    target_device_id: str
    target_machine_name: str
    target_cwd: str


async def _launch_managed_local_session_serialized(
    db: Session,
    params: ManagedLocalLaunchParams,
    *,
    resume_attempt_id: uuid.UUID | None = None,
    provider_thread_id: str | None = None,
) -> tuple[Any, ManagedLocalSessionLaunchResponse]:
    plan = build_managed_local_launch_plan(params)
    # Validate the provider-specific response contract before persisting the
    # launch. Catalogd remains the authority for the returned run identity.
    if resume_attempt_id is not None:
        from zerg.services.managed_local_launcher import managed_local_resume_run_id

        planned_run_id = str(managed_local_resume_run_id(plan.session_id, resume_attempt_id))
    else:
        planned_run_id = str(managed_local_run_id_for_session(plan.session_id))
    _managed_local_launch_response_from_plan(plan, run_id=planned_run_id)
    run_id = await _write_hot_managed_local_launch_readiness(
        plan,
        owner_id=params.owner_id,
        git_repo=params.git_repo,
        git_branch=params.git_branch,
        resume_attempt_id=resume_attempt_id,
        provider_thread_id=provider_thread_id,
    )
    launch_response = _managed_local_launch_response_from_plan(plan, run_id=run_id, owner_id=params.owner_id)
    return None, launch_response


async def _write_hot_managed_local_launch_readiness(
    plan,
    *,
    owner_id: int,
    git_repo: str | None,
    git_branch: str | None,
    resume_attempt_id: uuid.UUID | None = None,
    provider_thread_id: str | None = None,
) -> str:
    now = datetime.now(timezone.utc)
    expires_at = now + timedelta(seconds=_MANAGED_LOCAL_HOT_LAUNCH_LEASE_SECS)
    from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS
    from zerg.catalogd.client import CatalogRemoteError
    from zerg.catalogd.client import CatalogUnavailable
    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        raise ManagedLocalLaunchError(
            "Managed local launch is blocked because catalogd is unavailable; retry shortly.",
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
        )
    launch = {
        "owner_id": int(owner_id),
        "git_repo": git_repo,
        "git_branch": git_branch,
        "started_at": now.isoformat(),
        "expires_at": expires_at.isoformat(),
        "plan": {
            "session_id": str(plan.session_id),
            "provider": plan.provider,
            "provider_session_id": plan.provider_session_id,
            "device_id": plan.device_id,
            "cwd": plan.cwd,
            "project": plan.project,
            "display_name": plan.display_name,
            "managed_session_name": plan.managed_session_name,
            "permission_mode": plan.permission_mode,
            "launch_actor": plan.launch_actor,
            "launch_surface": plan.launch_surface,
            "environment": plan.environment,
            "origin_kind": plan.origin_kind,
            "hidden_from_default_timeline": plan.hidden_from_default_timeline,
            "managed_transport": plan.managed_transport,
            "attach_command": plan.attach_command,
            "provider_config": plan.provider_config,
        },
    }
    try:
        if resume_attempt_id is not None:
            result = await catalogd.call(
                "session.launch.local.resume.v2",
                {
                    "resume": {
                        "owner_id": int(owner_id),
                        "session_id": str(plan.session_id),
                        "provider": plan.provider,
                        "provider_thread_id": provider_thread_id,
                        "device_id": plan.device_id,
                        "cwd": plan.cwd,
                        "launch_actor": plan.launch_actor,
                        "launch_surface": plan.launch_surface,
                        "environment": plan.environment,
                        "origin_kind": plan.origin_kind,
                        "hidden_from_default_timeline": plan.hidden_from_default_timeline,
                        "resume_attempt_id": str(resume_attempt_id),
                        "started_at": now.isoformat(),
                        "expires_at": expires_at.isoformat(),
                    }
                },
                timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
            )
        else:
            result = await catalogd.call(
                "session.launch.local.create.v2",
                {"launch": launch},
                timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
            )
        run_id = str(result.get("run_id") or "").strip()
        if not run_id:
            raise RuntimeError("catalogd local launch response is missing run_id")
        catalog_provider_session_id = str(result.get("provider_session_id") or "").strip() or None
        expected_provider_session_id = str(plan.provider_session_id or "").strip() or None
        if catalog_provider_session_id != expected_provider_session_id:
            raise RuntimeError("catalogd local launch response returned a different provider_session_id")
        return run_id
    except CatalogUnavailable as exc:
        raise ManagedLocalLaunchError(
            "Managed local launch is blocked because catalogd is unavailable; retry shortly.",
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
        ) from exc
    except CatalogRemoteError as exc:
        if exc.code == "conflict":
            raise ManagedLocalLaunchError(
                str(exc) or "Managed local launch conflicts with an existing launch identity.",
                status_code=status.HTTP_409_CONFLICT,
            ) from exc
        if exc.retryable:
            raise ManagedLocalLaunchError(
                str(exc) or "Managed local launch is blocked because catalogd is temporarily unavailable; retry shortly.",
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            ) from exc
        # Server-built launch payloads that fail catalog validation are
        # programmer/contract bugs, not client retries.
        logger.exception("Managed local catalog launch rejected by catalogd")
        raise ManagedLocalLaunchError(
            str(exc) or "Managed local launch is blocked because catalogd rejected launch state.",
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
        ) from exc
    except Exception as exc:
        logger.exception("Managed local catalog launch transaction failed")
        raise ManagedLocalLaunchError(
            "Managed local launch is blocked because catalogd could not persist launch state.",
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
        ) from exc


class ManagedLocalThisDeviceLaunchRequest(BaseModel):
    """Request to start a managed local AI agent session on the calling device."""

    cwd: str = Field(..., min_length=1, description="Working directory on this device")
    provider: str = Field(
        "claude",
        description="AI provider CLI to launch (claude, codex, opencode, or antigravity)",
    )
    project: str | None = Field(None, description="Optional project label")
    git_repo: str | None = Field(None, description="Optional git repository path")
    git_branch: str | None = Field(None, description="Optional git branch name")
    display_name: str | None = Field(None, description="Optional display name for the session")
    machine_name: str | None = Field(
        None,
        description="Optional local Longhouse machine label override stored on the launched session",
    )
    native_claude_channels_available: bool | None = Field(
        None,
        description="Optional CLI capability hint for whether native Claude channels are available on this device",
    )
    claude_launch_env: dict[str, str] | None = Field(
        None,
        description="Optional allowlisted Claude launch env overrides to apply on the launching machine",
    )
    permission_mode: str = Field(
        "provider_local",
        description=(
            "Helm permission policy: 'provider_local' (default: Longhouse adds no permission flag and the provider "
            "keeps the user's own settings), 'bypass' (caller explicitly asks for the provider's skip-permissions "
            "flag), or 'remote_approve' (answer permission prompts via Longhouse). Console ignores this field: it "
            "always runs in the provider's most permissive mode."
        ),
    )
    provider_config: dict[str, object] | None = Field(
        None,
        description="Provider-specific launch config stored on the thread and spread into Console turn dispatch",
    )
    launch_actor: str | None = Field(None, description="Positive launch actor provenance when known")
    launch_surface: str | None = Field(None, description="Launch surface provenance when known")
    session_id: uuid.UUID | None = Field(
        None,
        description=(
            "Optional client-minted session UUID for Degraded Helm. Retries and later "
            "convergence must reuse this identity instead of minting a replacement."
        ),
    )
    provider_session_id: str | None = Field(
        None,
        min_length=1,
        max_length=512,
        description=("Optional client-minted provider-native identity for degraded Helm convergence"),
    )
    resume_attempt_id: uuid.UUID | None = Field(
        None,
        description="Idempotency identity for an explicit managed-session resume",
    )
    provider_thread_id: str | None = Field(
        None,
        min_length=1,
        max_length=512,
        description="Provider thread identity that the resumed run must retain",
    )


class SessionChatError(BaseModel):
    """Error response for session chat."""

    error: str
    code: str
    lock_info: SessionLockInfo | None = None


class SessionInputRequest(BaseModel):
    """User input targeted at a managed session."""

    text: str = Field(..., min_length=1, max_length=SESSION_INPUT_MAX_CHARS)
    intent: InputIntent = Field(INPUT_INTENT_AUTO, description="auto | steer | follow_up")
    client_request_id: str = Field(
        ...,
        min_length=1,
        max_length=64,
        description="Caller-owned idempotency key. If delivery is unknown, retry the exact payload with this same identity.",
    )
    report_id: UUID | None = Field(
        None,
        description="Optional immutable bug report to stage before a Console turn",
    )
    model: str | None = None
    effort: str | None = None
    async_accept: bool = Field(
        False,
        description=(
            "Opt-in fast return for Console turns: return outcome=queued as soon as the durable turn row is committed "
            "and dispatch over the control channel asynchronously."
        ),
    )

    @field_validator("text")
    @classmethod
    def _validate_text_utf8_size(cls, value: str) -> str:
        return validate_session_input_utf8_size(value)

    @model_validator(mode="after")
    def _commands_wait_for_idle(self) -> "SessionInputRequest":
        # A slash command never enters a running turn: sent as a steer it
        # becomes a follow-up and runs when the session is idle (services/slash_input.py).
        from zerg.services.slash_input import is_slash_command

        if self.intent == INPUT_INTENT_STEER and is_slash_command(self.text):
            self.intent = INPUT_INTENT_FOLLOW_UP
        return self


class SessionInputAttachmentSummary(BaseModel):
    filename: str
    mime_type: str
    byte_size: int
    url: str | None = Field(
        None,
        description="Owner-authenticated URL of the image; it expires 24 h after the send (then 404)",
    )


class QueuedInputSummary(BaseModel):
    """A server-owned input receipt with separate delivery and Console turn state."""

    id: int | None = None
    live_input_id: str | None = None
    client_request_id: str | None = None
    durable_event_id: str | None = None
    # When the linked event happened (provider clock), once ingest has seen
    # it: a client that has not loaded the event compares this with its page.
    event_at: datetime | None = None
    text: str
    origin: str = "user"
    intent: InputIntent
    status: InputStatus
    disposition: InputDisposition = Field(
        "accepted",
        description="Operation ownership. A returned receipt row is accepted even if delivery later fails or is cancelled.",
    )
    delivery_status: InputStatus | None = Field(
        None,
        description="Delivery lifecycle; this does not change operation disposition.",
    )
    last_error: str | None = Field(
        None,
        description="The stored failure, `<code>: <detail>`. For logic and debugging; show `last_error_message` to people.",
    )
    last_error_code: str | None = Field(None, description="The failure's code (`turn_ended`, `delivery_unknown`, ...).")
    last_error_retryable: bool = Field(
        False,
        description="True when the failure happened before the provider read the message, so sending it again as a new message cannot duplicate it. Clients offer Retry from this.",
    )
    last_error_message: str | None = Field(
        None,
        description="One plain sentence for a person: what happened to this message and what to do. Clients render it verbatim.",
    )
    created_at: datetime | None = None
    attachments: list[SessionInputAttachmentSummary] = Field(default_factory=list)
    turn: "ConsoleTurnReceiptResponse | None" = None


class ConsoleTurnReceiptResponse(BaseModel):
    turn_id: str
    receipt_id: str | None = None
    run_id: str | None = None
    state: str
    origin: str = "user"
    is_fresh: bool | None = Field(
        None,
        description="Terminal turns are authoritative; for nonterminal turns, true means the last update is within the Runtime Host's current-work freshness horizon.",
    )


class InputCommandResponse(BaseModel):
    """The slash command a send was, as the provider answered it when the send returned."""

    name: str = Field(..., description="The command's name without the slash")
    ran: bool = Field(
        ...,
        description=(
            "True when the provider answered the command itself (it ran, and said whether a model turn began); "
            "false when the command was typed into the provider's terminal, or the provider could not tell yet"
        ),
    )
    turn_started: bool | None = Field(None, description="Whether the command opened a model turn, when the provider said")


def dispatched_command(payload: object) -> InputCommandResponse | None:
    """The command a delivered send was, from the engine's send result (engine slash_input::mark_result)."""

    if not isinstance(payload, dict):
        return None
    name = payload.get("command")
    if not isinstance(name, str) or not name:
        return None
    turn_started = payload.get("turn_started")
    turn_started = turn_started if isinstance(turn_started, bool) else None
    return InputCommandResponse(name=name, ran=turn_started is not None, turn_started=turn_started)


class SessionInputResponse(BaseModel):
    """Shape returned from POST /api/sessions/{id}/input."""

    outcome: InputOutcome = Field(..., description="sent | queued | unknown")
    disposition: InputDisposition = Field(
        default="accepted",
        description="Operation ownership, separate from delivery outcome and Console turn state.",
    )
    input_id: int | None = None
    live_input_id: str | None = None
    client_request_id: str | None = None
    turn: ConsoleTurnReceiptResponse | None = None
    intent: InputIntent
    queued: list[QueuedInputSummary] = Field(default_factory=list)
    command: InputCommandResponse | None = Field(
        default=None,
        description="Set when the send was a slash command delivered before the response returned: what the provider answered",
    )


class PauseRequestListResponse(BaseModel):
    requests: list[SessionPauseRequestProjectionResponse]
    total: int


class PauseRequestResponseRequest(BaseModel):
    decision: str = Field("answer", description="answer | reject | cancel")
    answers: dict[str, Any] | None = None
    content: Any | None = None
    message: str | None = Field(None, max_length=4000)


class PauseRequestResponseResponse(BaseModel):
    status: str
    pause_request: SessionPauseRequestProjectionResponse


class SessionInterruptResponse(BaseModel):
    interrupt_dispatched: bool
    confirmed_stopped: bool = False
    session_id: str
    exit_code: int | None = None
    error: str | None = None
    released_lock: bool = False
    # Stop of a parked Console invocation only. The invocation is closed either
    # way; this says whether its processes are gone (`complete`), outlived the
    # kill (`survivors`), or were left alone because they could not be proven
    # this session's (`unverified`). The session's close notice says the same.
    # close_note is the engine's diagnostic note on the close, if any.
    cleanup: Literal["complete", "survivors", "unverified"] | None = None
    close_note: str | None = None


async def _interrupt_live_session_response(
    *,
    db: Session,
    owner_id: int,
    source_session,
    request_id: str,
) -> SessionInterruptResponse:
    """Dispatch managed-local interrupt through the single control service."""
    from zerg.services.managed_local_control import interrupt_managed_local_session

    lock_scope_id = session_lock_scope_id(source_session.id)

    try:
        result = await interrupt_managed_local_session(
            db=db,
            owner_id=owner_id,
            session=source_session,
            request_id=request_id,
        )
    except Exception as exc:
        released_lock = await session_lock_manager.release(lock_scope_id)
        if released_lock:
            logger.warning(
                "[%s] Released managed-local session lock after interrupt dispatch error for %s",
                request_id,
                source_session.id,
            )
        logger.exception("[%s] Error dispatching managed-local interrupt for %s", request_id, source_session.id)
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail={
                "error_code": "interrupt_dispatch_error",
                "message": f"Internal error: {str(exc)[:200]}",
                "released_lock": released_lock,
                "confirmed_stopped": False,
            },
        ) from exc

    released_lock = await session_lock_manager.release(lock_scope_id)
    if released_lock:
        logger.warning(
            "[%s] Released managed-local session lock during interrupt for %s",
            request_id,
            source_session.id,
        )
    if not result.ok:
        raise HTTPException(
            status_code=status.HTTP_424_FAILED_DEPENDENCY,
            detail={
                "code": "interrupt_failed",
                "error_code": "interrupt_failed",
                "message": str(result.error or "Managed local interrupt failed"),
                "exit_code": result.exit_code,
                "released_lock": released_lock,
                "confirmed_stopped": False,
            },
        )

    return SessionInterruptResponse(
        interrupt_dispatched=True,
        confirmed_stopped=False,
        session_id=str(source_session.id),
        exit_code=result.exit_code,
        released_lock=released_lock,
    )


class SessionTerminateResponse(BaseModel):
    terminate_dispatched: bool
    session_id: str
    exit_code: int | None = None
    error: str | None = None
    released_lock: bool = False


async def _terminate_live_session_response(
    *,
    db: Session,
    owner_id: int,
    source_session,
    request_id: str,
) -> SessionTerminateResponse:
    """Dispatch managed-local terminate through the single control service."""
    from zerg.services.managed_local_control import terminate_managed_local_session

    lock_scope_id = session_lock_scope_id(source_session.id)

    try:
        result = await terminate_managed_local_session(
            db=db,
            owner_id=owner_id,
            session=source_session,
            request_id=request_id,
        )
    except Exception as exc:
        released_lock = await session_lock_manager.release(lock_scope_id)
        if released_lock:
            logger.warning(
                "[%s] Released managed-local session lock after terminate dispatch error for %s",
                request_id,
                source_session.id,
            )
        logger.exception("[%s] Error dispatching managed-local terminate for %s", request_id, source_session.id)
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail={
                "error_code": "terminate_dispatch_error",
                "message": f"Internal error: {str(exc)[:200]}",
                "released_lock": released_lock,
            },
        ) from exc

    released_lock = await session_lock_manager.release(lock_scope_id)
    if released_lock:
        logger.warning(
            "[%s] Released managed-local session lock during terminate for %s",
            request_id,
            source_session.id,
        )
    if not result.ok:
        raise HTTPException(
            status_code=status.HTTP_424_FAILED_DEPENDENCY,
            detail={
                "code": "terminate_failed",
                "error_code": "terminate_failed",
                "message": str(result.error or "Managed local terminate failed"),
                "exit_code": result.exit_code,
                "released_lock": released_lock,
            },
        )

    return SessionTerminateResponse(
        terminate_dispatched=True,
        session_id=str(source_session.id),
        exit_code=result.exit_code,
        released_lock=released_lock,
    )


async def _catalog_interactions(*, session_id: uuid.UUID, status_filter: str | None) -> list[dict[str, Any]]:
    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="live interaction catalog unavailable")
    try:
        result = await catalogd.call(
            "interaction.list.v2",
            {"session_id": str(session_id), "status": status_filter, "limit": 20},
            timeout_seconds=1.0,
        )
    except Exception as exc:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="live interaction catalog unavailable") from exc
    return [item for item in result.get("interactions", []) if isinstance(item, dict)]


def _interaction_projection(interaction: dict[str, Any]) -> dict[str, Any]:
    projection = dict(interaction.get("projection") or {})
    projection["status"] = interaction.get("status")
    projection["can_respond"] = interaction.get("can_respond") is True
    projection["resolved_at"] = interaction.get("resolved_at")
    return projection


async def _resolve_answered_interaction(
    *,
    session_id: uuid.UUID,
    interaction_id: str,
    status_value: str,
    response_payload: dict[str, Any],
    response_text: str | None,
) -> dict[str, Any]:
    try:
        return await _resolve_catalog_interaction(
            session_id=session_id,
            interaction_id=interaction_id,
            status_value=status_value,
            response_payload=response_payload,
            response_text=response_text,
        )
    except HTTPException as exc:
        detail = exc.detail if isinstance(exc.detail, dict) else {}
        if exc.status_code != status.HTTP_409_CONFLICT or detail.get("code") != "pause_request_not_pending":
            raise
    interactions = await _catalog_interactions(session_id=session_id, status_filter=None)
    current = next((item for item in interactions if str(item.get("id") or "") == interaction_id), None)
    if current is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="pause request not found for this session")
    return current


async def _resolve_catalog_interaction(
    *,
    session_id: uuid.UUID,
    interaction_id: str,
    status_value: str,
    response_payload: dict[str, Any],
    response_text: str | None,
) -> dict[str, Any]:
    from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS
    from zerg.catalogd.client import CatalogRemoteError
    from zerg.catalogd.client import CatalogUnavailable
    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="live interaction catalog unavailable")
    resolved_at = datetime.now(timezone.utc)
    try:
        result = await catalogd.call(
            "interaction.resolve.v2",
            {
                "session_id": str(session_id),
                "interaction_id": interaction_id,
                "status": status_value,
                "response_payload": response_payload,
                "response_text": response_text,
                "resolved_at": resolved_at.isoformat(),
            },
            # Answering a provider question is a user-initiated mutation, not a
            # hot read. Under the read budget, ordinary write latency reported
            # an answer that had actually been recorded as a failure.
            timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
        )
    except CatalogUnavailable as exc:
        if exc.outcome_unknown:
            # The answer may already be recorded. Saying it failed sends the
            # user back to retry, and the retry meets the 409 below telling
            # them it has already resolved -- two contradictory messages for a
            # decision that worked.
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={
                    "code": "pause_response_outcome_unknown",
                    "error_code": "pause_response_outcome_unknown",
                    "message": (
                        "Your answer may already have been recorded; the catalog did not answer in time. "
                        "Re-read this request before answering again."
                    ),
                    "retryable": False,
                    "refetch_required": True,
                },
            ) from exc
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="live interaction resolution failed") from exc
    except CatalogRemoteError as exc:
        # Preserve what the catalog actually said. A bare `except Exception`
        # collapsed conflict and not_found into a generic 503 and hid genuine
        # programming errors behind an infrastructure-shaped message.
        status_code = {
            "not_found": status.HTTP_404_NOT_FOUND,
            "forbidden": status.HTTP_403_FORBIDDEN,
            "conflict": status.HTTP_409_CONFLICT,
        }.get(exc.code, status.HTTP_503_SERVICE_UNAVAILABLE)
        raise HTTPException(status_code=status_code, detail=str(exc)) from exc
    reason = result.get("reason")
    if result.get("found") is not True:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="pause request not found for this session")
    if result.get("resolved") is not True:
        code = "pause_request_not_answerable" if reason == "not_answerable" else "pause_request_not_pending"
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={
                "code": code,
                "error_code": code,
                "message": "Answer this request in the terminal."
                if reason == "not_answerable"
                else "This provider question has already resolved.",
                "pause_request_id": interaction_id,
            },
        )
    return result["interaction"]


async def _list_pause_requests_response(
    *,
    source_session,
    status_filter: str | None,
    db: Session,
) -> PauseRequestListResponse:
    interactions = await _catalog_interactions(session_id=source_session.id, status_filter=status_filter)
    requests = [_interaction_projection(item) for item in interactions]
    return PauseRequestListResponse(requests=requests, total=len(requests))


async def _respond_to_pause_request(
    *,
    source_session,
    owner_id: int,
    pause_request_id: str,
    body: PauseRequestResponseRequest,
    db: Session,
) -> PauseRequestResponseResponse:
    return await _respond_to_live_pause_request(
        source_session=source_session,
        owner_id=owner_id,
        pause_request_id=pause_request_id,
        body=body,
        db=db,
    )


async def _respond_to_live_pause_request(
    *,
    source_session,
    owner_id: int,
    pause_request_id: str,
    body: PauseRequestResponseRequest,
    db: Session,
) -> PauseRequestResponseResponse:
    interactions = await _catalog_interactions(session_id=source_session.id, status_filter=None)
    interaction = next((item for item in interactions if str(item.get("id") or "") == pause_request_id), None)
    if interaction is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="pause request not found for this session")
    projection = _interaction_projection(interaction)
    if interaction.get("status") != PAUSE_PENDING_STATUS:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={
                "code": "pause_request_not_pending",
                "error_code": "pause_request_not_pending",
                "message": "This provider question has already resolved.",
                "pause_request_id": pause_request_id,
            },
        )
    if not bool(interaction.get("can_respond")):
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={
                "code": "pause_request_not_answerable",
                "error_code": "pause_request_not_answerable",
                "message": "Answer this request in the terminal.",
                "pause_request_id": pause_request_id,
            },
        )
    decision = str(body.decision or "answer").strip().lower() or "answer"
    if decision not in {"answer", "reject", "cancel"}:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="decision must be answer, reject, or cancel")
    answers = dict(body.answers or {})
    message = str(body.message or body.content or "").strip() or None
    if message is None and answers:
        labels = {
            str(item.get("id") or ""): str(item.get("question") or item.get("header") or item.get("id") or "")
            for item in projection.get("questions", [])
            if isinstance(item, dict)
        }
        message = (
            "; ".join(
                f"{labels.get(str(key), str(key))}: {', '.join(map(str, value)) if isinstance(value, list) else value}"
                for key, value in answers.items()
            )
            or None
        )
    request_key = str(interaction.get("request_key") or "").strip()
    status_value = "resolved" if decision == "answer" else "rejected"
    if interaction.get("reply_transport") in {REPLY_TRANSPORT_CLAUDE_PULL, REPLY_TRANSPORT_CURSOR_POLL}:
        permission_decision = "allow" if decision == "answer" else "deny"
        resolved = await _resolve_catalog_interaction(
            session_id=source_session.id,
            interaction_id=pause_request_id,
            status_value=status_value,
            response_payload={
                "permissionDecision": permission_decision,
                "permissionDecisionReason": message or f"Longhouse {permission_decision}",
                "decision": decision,
            },
            response_text=message,
        )
        return PauseRequestResponseResponse(status=status_value, pause_request=_interaction_projection(resolved))

    if interaction.get("reply_transport") == REPLY_TRANSPORT_CONSOLE_PUSH:
        from zerg.services.console_turns import answer_console_pause_request

        console_answer = await answer_console_pause_request(
            owner_id=owner_id,
            session_id=source_session.id,
            run_id=str(interaction.get("run_id") or "").strip() or None,
            request_key=request_key,
            provider_request_id=str(interaction.get("provider_request_id") or "").strip() or None,
            decision=decision,
            answers=answers,
            content=body.content,
            message=message,
            command_id=f"pause-{pause_request_id}",
        )
        if console_answer.failure is None:
            result = ManagedLocalSendResult(ok=True, exit_code=0, response_data=console_answer.pause_response)
        else:
            code, error = console_answer.failure
            result = ManagedLocalSendResult(ok=False, error=error, failure_reason=code)
    else:
        result = await answer_pause_request_on_managed_local_session(
            db=db,
            owner_id=owner_id,
            session=source_session,
            request_key=request_key,
            decision=decision,
            answers=answers,
            content=body.content,
            message=message,
            # The provider's own id for the wait (OpenCode's permission id, Claude's
            # tool_use_id), so an answer can never land on a newer question.
            provider_request_id=str(interaction.get("provider_request_id") or "").strip() or None,
            request_id=f"pause-{pause_request_id}",
        )
    if not result.ok and result.failure_reason == "question_not_answerable":
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={
                "code": "pause_request_not_answerable",
                "error_code": "pause_request_not_answerable",
                "message": str(result.error or "This question can only be answered in the terminal now."),
                "pause_request_id": pause_request_id,
                "retryable": False,
                "refetch_required": True,
            },
        )
    if not result.ok:
        raise HTTPException(
            status_code=status.HTTP_424_FAILED_DEPENDENCY,
            detail={
                "code": "pause_response_dispatch_failed",
                "error_code": "pause_response_dispatch_failed",
                "message": str(result.error or "Failed to dispatch pause response command"),
                "pause_request_id": pause_request_id,
                "retryable": True,
                "refetch_required": True,
            },
        )
    bridge_response = dict(result.response_data or {})
    response_payload = bridge_response.get("response_payload")
    if not isinstance(response_payload, dict):
        response_payload = {
            "decision": decision,
            "answers": answers,
            "content": body.content,
            "message": message,
            "dispatch_ok": result.ok,
            "exit_code": result.exit_code,
            "bridge_response": bridge_response or None,
        }
    response_text = str(bridge_response.get("response_text") or message or "").strip() or None
    # The machine delivered the answer. The provider may report the question
    # closed before this resolve lands (Claude's mod reports it at once); that
    # is the same outcome, not a conflict, so the answer still succeeds.
    resolved = await _resolve_answered_interaction(
        session_id=source_session.id,
        interaction_id=pause_request_id,
        status_value=status_value,
        response_payload=response_payload,
        response_text=response_text,
    )
    return PauseRequestResponseResponse(status=status_value, pause_request=_interaction_projection(resolved))


# ---------------------------------------------------------------------------
# Endpoints
# ---------------------------------------------------------------------------


@router.post("/{session_id}/send-live")
async def send_to_live_session(
    session_id: str,
    body: SessionMessageRequest,
    db: Session = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
):
    """Send text into the live managed-local session and return a fast JSON ack."""
    request_id = str(uuid.uuid4())[:8]
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    logger.info(f"[{request_id}] Live session send request for session {source_session.id}")
    _assert_live_session_send_available(db, source_session, owner_id=current_user.id)
    lock_scope_id = await _acquire_session_lock_or_raise(source_session=source_session, request_id=request_id)
    try:
        return await _build_managed_local_chat_response(
            source_session=source_session,
            owner_id=current_user.id,
            message=body.message,
            request_id=request_id,
            lock_scope_id=lock_scope_id,
            db=db,
        )
    except HTTPException:
        await session_lock_manager.release(lock_scope_id, request_id)
        raise
    except Exception as exc:
        await session_lock_manager.release(lock_scope_id, request_id)
        logger.exception(f"[{request_id}] Error in send_to_live_session")
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail=f"Internal error: {str(exc)[:200]}",
        ) from exc


@agents_router.post("/{session_id}/send-live")
async def send_to_live_session_agents(
    session_id: str,
    body: SessionMessageRequest,
    request: Request,
    db: Session = Depends(_catalog_control_db_dependency),
    device_token: DeviceToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
):
    """Machine-facing explicit live-send surface for managed-local sessions."""
    settings = get_settings()
    principal = caller_principal(device_token)
    resolved_device_token = principal if isinstance(principal, DeviceToken) else None

    request_id = str(uuid.uuid4())[:8]
    # Authorize and resolve the caller before any session read, so the load can
    # be owner-scoped and an unauthorized caller never learns a session exists.
    _authorize_live_send(
        request=request,
        device_token=resolved_device_token,
        auth_disabled=settings.auth_disabled,
    )
    owner_id = _resolve_agents_owner_id(db, resolved_device_token)
    source_session = _load_session_for_continuation(db, session_id, owner_id=owner_id)
    _assert_live_session_send_available(db, source_session, owner_id=owner_id)
    lock_scope_id = await _acquire_session_lock_or_raise(source_session=source_session, request_id=request_id)

    try:
        return await _build_managed_local_chat_response(
            source_session=source_session,
            owner_id=owner_id,
            message=body.message,
            request_id=request_id,
            lock_scope_id=lock_scope_id,
            db=db,
        )
    except HTTPException:
        await session_lock_manager.release(lock_scope_id, request_id)
        raise
    except Exception as exc:
        await session_lock_manager.release(lock_scope_id, request_id)
        logger.exception(f"[{request_id}] Error in send_to_live_session_agents")
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail=f"Internal error: {str(exc)[:200]}",
        ) from exc


@router.post("/{session_id}/interrupt-live", response_model=SessionInterruptResponse)
async def interrupt_live_session(
    session_id: str,
    db: Session = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> SessionInterruptResponse:
    """Browser-authenticated explicit interrupt for managed-local sessions."""
    request_id = str(uuid.uuid4())[:8]
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    _assert_live_session_action_available(db, source_session, action="interrupt", owner_id=current_user.id)
    return await _interrupt_live_session_response(
        db=db,
        owner_id=current_user.id,
        source_session=source_session,
        request_id=request_id,
    )


@router.post("/{session_id}/turns/current/interrupt", response_model=SessionInterruptResponse)
async def interrupt_current_console_turn(
    session_id: UUID,
    db: Session | None = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> SessionInterruptResponse:
    """Interrupt the current headless Console invocation on its owning machine."""
    try:
        result = await interrupt_console_turn(db, owner_id=current_user.id, session_id=session_id)
    except ConsoleTurnUnavailable as exc:
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail={"code": exc.code, "message": str(exc)}) from exc
    if not result.dispatched:
        raise HTTPException(status_code=status.HTTP_424_FAILED_DEPENDENCY, detail={"code": "interrupt_failed", "message": result.error})
    return SessionInterruptResponse(
        interrupt_dispatched=True,
        session_id=str(session_id),
        cleanup=result.cleanup,
        close_note=result.close_note,
    )


@agents_router.post("/{session_id}/interrupt-live", response_model=SessionInterruptResponse)
async def interrupt_live_session_agents(
    session_id: str,
    request: Request,
    db: Session = Depends(_catalog_control_db_dependency),
    device_token: DeviceToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionInterruptResponse:
    """Machine-facing explicit interrupt for managed-local sessions.

    A successful response means the interrupt command was dispatched on the
    source machine. It does not confirm that the provider stopped the turn.
    """
    settings = get_settings()
    principal = caller_principal(device_token)
    resolved_device_token = principal if isinstance(principal, DeviceToken) else None

    request_id = str(uuid.uuid4())[:8]
    _authorize_live_send(
        request=request,
        device_token=resolved_device_token,
        auth_disabled=settings.auth_disabled,
    )
    owner_id = _resolve_agents_owner_id(db, resolved_device_token)
    source_session = _load_session_for_continuation(db, session_id, owner_id=owner_id)
    _assert_live_session_action_available(db, source_session, action="interrupt", owner_id=owner_id)
    return await _interrupt_live_session_response(
        db=db,
        owner_id=owner_id,
        source_session=source_session,
        request_id=request_id,
    )


@agents_router.post("/{session_id}/turns/current/interrupt", response_model=SessionInterruptResponse)
async def interrupt_current_console_turn_agents(
    session_id: UUID,
    request: Request,
    db: Session | None = Depends(_catalog_control_db_dependency),
    device_token: DeviceToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionInterruptResponse:
    settings = get_settings()
    principal = caller_principal(device_token)
    resolved_token = principal if isinstance(principal, DeviceToken) else None
    _authorize_live_send(request=request, device_token=resolved_token, auth_disabled=settings.auth_disabled)
    owner_id = _resolve_agents_owner_id(db, resolved_token)
    try:
        result = await interrupt_console_turn(db, owner_id=owner_id, session_id=session_id)
    except ConsoleTurnUnavailable as exc:
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail={"code": exc.code, "message": str(exc)}) from exc
    if not result.dispatched:
        raise HTTPException(status_code=status.HTTP_424_FAILED_DEPENDENCY, detail={"code": "interrupt_failed", "message": result.error})
    return SessionInterruptResponse(
        interrupt_dispatched=True,
        session_id=str(session_id),
        cleanup=result.cleanup,
        close_note=result.close_note,
    )


@router.post("/{session_id}/terminate-live", response_model=SessionTerminateResponse)
async def terminate_live_session(
    session_id: str,
    db: Session = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> SessionTerminateResponse:
    """Browser-authenticated explicit terminate for managed-local sessions."""
    request_id = str(uuid.uuid4())[:8]
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    _assert_live_session_action_available(db, source_session, action="terminate", owner_id=current_user.id)
    return await _terminate_live_session_response(
        db=db,
        owner_id=current_user.id,
        source_session=source_session,
        request_id=request_id,
    )


@agents_router.post("/{session_id}/terminate-live", response_model=SessionTerminateResponse)
async def terminate_live_session_agents(
    session_id: str,
    request: Request,
    db: Session = Depends(_catalog_control_db_dependency),
    device_token: DeviceToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionTerminateResponse:
    """Machine-facing explicit terminate for managed-local sessions.

    A successful response means the terminate command was dispatched on the
    source machine (the engine signalled the provider child). It is not a
    confirmation that the OS has reaped the process, though most managed
    transports kill the child synchronously.
    """
    settings = get_settings()
    principal = caller_principal(device_token)
    resolved_device_token = principal if isinstance(principal, DeviceToken) else None

    request_id = str(uuid.uuid4())[:8]
    _authorize_live_send(
        request=request,
        device_token=resolved_device_token,
        auth_disabled=settings.auth_disabled,
    )
    owner_id = _resolve_agents_owner_id(db, resolved_device_token)
    source_session = _load_session_for_continuation(db, session_id, owner_id=owner_id)
    _assert_live_session_action_available(db, source_session, action="terminate", owner_id=owner_id)
    return await _terminate_live_session_response(
        db=db,
        owner_id=owner_id,
        source_session=source_session,
        request_id=request_id,
    )


@router.get("/{session_id}/pause-requests", response_model=PauseRequestListResponse)
async def list_pause_requests_endpoint(
    session_id: str,
    status_filter: str | None = PAUSE_PENDING_STATUS,
    db: Session = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> PauseRequestListResponse:
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    return await _list_pause_requests_response(
        source_session=source_session,
        status_filter=status_filter,
        db=db,
    )


@router.post("/{session_id}/pause-requests/{pause_request_id}/response", response_model=PauseRequestResponseResponse)
async def respond_to_pause_request_endpoint(
    session_id: str,
    pause_request_id: str,
    body: PauseRequestResponseRequest,
    db: Session = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> PauseRequestResponseResponse:
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    # A device token presented as a bearer answers only its own machine's prompts.
    require_session_on_own_device(current_user, source_session, action="answer prompts")
    return await _respond_to_pause_request(
        source_session=source_session,
        owner_id=current_user.id,
        pause_request_id=pause_request_id,
        body=body,
        db=db,
    )


@agents_router.get("/{session_id}/pause-requests", response_model=PauseRequestListResponse)
async def list_pause_requests_agents(
    session_id: str,
    request: Request,
    status_filter: str | None = PAUSE_PENDING_STATUS,
    db: Session = Depends(_catalog_control_db_dependency),
    device_token: DeviceToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> PauseRequestListResponse:
    settings = get_settings()
    principal = caller_principal(device_token)
    resolved_device_token = principal if isinstance(principal, DeviceToken) else None
    _authorize_live_send(
        request=request,
        device_token=resolved_device_token,
        auth_disabled=settings.auth_disabled,
    )
    owner_id = _resolve_agents_owner_id(db, resolved_device_token)
    source_session = _load_session_for_continuation(db, session_id, owner_id=owner_id)
    return await _list_pause_requests_response(
        source_session=source_session,
        status_filter=status_filter,
        db=db,
    )


@agents_router.post("/{session_id}/pause-requests/{pause_request_id}/response", response_model=PauseRequestResponseResponse)
async def respond_to_pause_request_agents(
    session_id: str,
    pause_request_id: str,
    body: PauseRequestResponseRequest,
    request: Request,
    db: Session = Depends(_catalog_control_db_dependency),
    device_token: DeviceToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> PauseRequestResponseResponse:
    settings = get_settings()
    principal = caller_principal(device_token)
    resolved_device_token = principal if isinstance(principal, DeviceToken) else None
    _authorize_live_send(
        request=request,
        device_token=resolved_device_token,
        auth_disabled=settings.auth_disabled,
    )
    owner_id = _resolve_agents_owner_id(db, resolved_device_token)
    source_session = _load_session_for_continuation(db, session_id, owner_id=owner_id)
    if not settings.auth_disabled:
        require_session_on_own_device(resolved_device_token, source_session, action="answer prompts")
    return await _respond_to_pause_request(
        source_session=source_session,
        owner_id=owner_id,
        pause_request_id=pause_request_id,
        body=body,
        db=db,
    )


@router.post("/managed-local/this-device", response_model=ManagedLocalSessionLaunchResponse)
async def launch_managed_local_this_device(
    body: ManagedLocalThisDeviceLaunchRequest,
    db: Session = Depends(_catalog_control_db_dependency),
    device_token: DeviceToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
):
    """Start a managed local AI agent session on the calling machine's Machine Agent."""

    settings = get_settings()
    owner_id = _resolve_agents_owner_id(db, device_token)
    token_device_id = str(getattr(device_token, "device_id", "") or "").strip()
    machine_name = (body.machine_name or "").strip() or token_device_id
    if not token_device_id and settings.auth_disabled:
        token_device_id = machine_name
    if not token_device_id:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="Device token is missing device_id")
    # machine_name is a display label; routing is always by device_id.
    device_id = token_device_id

    if (body.resume_attempt_id is None) != (body.provider_thread_id is None):
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="resume_attempt_id and provider_thread_id must be supplied together",
        )
    if body.resume_attempt_id is not None and body.session_id is None:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="managed resume requires session_id",
        )

    try:
        params = ManagedLocalLaunchParams(
            owner_id=owner_id,
            device_id=device_id,
            cwd=body.cwd,
            provider=body.provider,
            project=body.project,
            git_repo=body.git_repo,
            git_branch=body.git_branch,
            display_name=body.display_name,
            machine_name=machine_name,
            native_claude_channels_available=body.native_claude_channels_available,
            claude_launch_env=body.claude_launch_env,
            permission_mode=body.permission_mode,
            launch_actor=body.launch_actor,
            launch_surface=body.launch_surface,
            session_id=body.session_id,
            provider_session_id=body.provider_session_id or body.provider_thread_id,
            provider_config=body.provider_config,
        )
        # Managed-local launch is user-facing and hot-path critical. Claim live
        # readiness first; the archive row converges through LiveArchiveOutbox.
        if body.resume_attempt_id is None:
            result, launch_response = await _launch_managed_local_session_serialized(db, params)
        else:
            result, launch_response = await _launch_managed_local_session_serialized(
                db,
                params,
                resume_attempt_id=body.resume_attempt_id,
                provider_thread_id=body.provider_thread_id,
            )
    except ManagedLocalLaunchError as exc:
        if db is not None:
            db.rollback()
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc
    except Exception as exc:
        if db is not None:
            db.rollback()
        logger.exception("Managed local launch for this device failed unexpectedly")
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail="Managed local launch failed",
        ) from exc

    if result is not None:
        from zerg.services.session_pubsub import publish_session_runtime_update

        publish_session_runtime_update(
            session_id=str(result.session.id),
            provider=str(result.session.provider or body.provider or ""),
            source="managed_local_launch",
        )

    return launch_response


@router.post("/console", response_model=ConsoleSessionCreateResponse, status_code=status.HTTP_201_CREATED)
async def create_console_session_endpoint(
    body: ConsoleSessionCreateRequest,
    db: Session | None = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> ConsoleSessionCreateResponse:
    """Create an empty Console conversation without starting a provider."""

    provider = body.provider.strip().lower()
    capability = f"{provider}.turn_start"
    registry = get_machine_control_channel_registry()
    if not await capability_ready(registry, owner_id=int(current_user.id), device_id=body.device_id, capability=capability):
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={"code": "adapter_unavailable", "message": f"Machine Agent does not advertise {capability}"},
        )
    not_ready = provider_not_ready_detail(registry, owner_id=int(current_user.id), device_id=body.device_id, provider=provider)
    if not_ready is not None:
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail=not_ready)
    try:
        effort = resolve_console_effort(provider, body.effort)
        created = await create_empty_console_session(
            db,
            owner_id=int(current_user.id),
            provider=provider,
            device_id=body.device_id,
            cwd=body.cwd,
            project=body.project,
            display_name=body.display_name,
            provider_config={
                **({"model": body.model.strip()} if body.model and body.model.strip() else {}),
                **({"effort": effort} if effort else {}),
            },
            launch_surface=body.launch_surface,
            session_id=body.session_id,
            thread_id=body.thread_id,
        )
    except ValueError as exc:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=str(exc)) from exc
    note_provider_launched(int(current_user.id), provider)
    return ConsoleSessionCreateResponse(
        session_id=str(created.session_id),
        thread_id=str(created.thread_id),
        created=created.created,
    )


@router.post(
    "/{session_id}/branches",
    response_model=SessionBranchCreateResponse,
    status_code=status.HTTP_201_CREATED,
)
async def create_session_branch_endpoint(
    session_id: UUID,
    body: SessionBranchCreateRequest,
    response: Response,
    db: Session | None = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> SessionBranchCreateResponse:
    """Branch an ended Helm session into a new Console session on its machine."""

    owner_id = int(current_user.id)
    parent = await asyncio.to_thread(
        _sessions_router.session_detail_payload,
        session_id=session_id,
        response=response,
        db=db,
        _auth=None,
        owner_id=owner_id,
    )

    # One served fact, computed by the projector, read by both the button and
    # this endpoint. Three gates evaluated here would be a second implementation
    # of "can this be branched", and the visible symptom of drift would be a
    # button offering something the server refuses.
    control = parent.session_state.control
    branch_action = control.actions.branch if control is not None else None
    if branch_action is None or branch_action.state != "available":
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={
                "code": branch_action.reason if branch_action is not None else "control_unknown",
                "message": "This session cannot be branched right now",
            },
        )

    try:
        branch = await create_branch_with_first_turn(
            owner_id=owner_id,
            parent_session_id=session_id,
            message=body.message,
            client_request_id=body.client_request_id,
            display_name=body.display_name,
            launch_surface=body.launch_surface,
        )
    except ConsoleTurnConflict as exc:
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail=str(exc)) from exc
    except ConsoleTurnUnavailable as exc:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={"code": exc.code, "message": str(exc)},
        ) from exc

    return SessionBranchCreateResponse(
        session_id=str(branch.session_id),
        thread_id=str(branch.thread_id),
        turn_id=str(branch.turn_id),
        run_id=str(branch.run_id) if branch.run_id else None,
        state=branch.state,
        created=branch.created,
    )


@router.get(
    "/{session_id}/continuation-targets",
    response_model=SessionContinuationTargetsResponse,
)
async def list_session_continuation_targets_endpoint(
    session_id: UUID,
    response: Response,
    db: Session | None = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> SessionContinuationTargetsResponse:
    """List enrolled machines that can run or continue this session."""

    from zerg.services.session_continuation import list_continuation_targets

    owner_id = int(current_user.id)
    parent = await asyncio.to_thread(
        _sessions_router.session_detail_payload,
        session_id=session_id,
        response=response,
        db=db,
        _auth=None,
        owner_id=owner_id,
    )
    provider = str(parent.provider or "").strip().lower()
    targets = await list_continuation_targets(
        owner_id=owner_id,
        parent_session_id=session_id,
        provider=provider,
        origin_device_id=parent.device_id,
        origin_cwd=parent.cwd,
        origin_git_repo=parent.git_repo,
        origin_project=parent.project,
        has_provider_thread_id=bool(parent.provider_session_id),
        parent_last_activity_at=parent.last_activity_at,
    )
    origin_machine_name = (
        parent.capabilities.target_machine_name
        if parent.capabilities is not None and parent.capabilities.target_machine_name
        else next((item.machine_name for item in targets if item.is_origin), None)
    )
    return SessionContinuationTargetsResponse(
        provider=provider,
        origin_device_id=parent.device_id,
        origin_machine_name=origin_machine_name,
        targets=[
            SessionContinuationTargetItem(
                device_id=item.device_id,
                machine_name=item.machine_name,
                online=item.online,
                is_origin=item.is_origin,
                mechanism=item.mechanism,
                default_cwd=item.default_cwd,
                workspaces=list(item.workspaces),
                provider_available=item.provider_available,
                other_providers=list(item.other_providers),
                unavailable_reason=item.unavailable_reason,
            )
            for item in targets
        ],
    )


def _continuation_ancestors(parent: Any) -> list[UUID] | None:
    lineage = getattr(parent, "_continuation_lineage", None)
    raw_ancestors = lineage.get("path_session_ids") if isinstance(lineage, dict) else None
    ancestor_uuids: list[UUID] | None = None
    if isinstance(raw_ancestors, list) and len(raw_ancestors) > 1:
        parsed_ancestors: list[UUID] = []
        for raw_sid in raw_ancestors:
            try:
                parsed_ancestors.append(UUID(str(raw_sid)))
            except ValueError:
                continue
        if parsed_ancestors:
            ancestor_uuids = parsed_ancestors
    return ancestor_uuids


@router.get("/{session_id}/continuation-brief")
async def preview_agent_handoff(
    session_id: UUID,
    response: Response,
    db: Session | None = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> AgentHandoffPreview:
    from zerg.services.session_continuation import agent_handoff
    from zerg.services.session_continuation import brief_digest
    from zerg.services.session_processing.tokens import count_tokens

    owner_id = int(current_user.id)
    parent = await asyncio.to_thread(
        _sessions_router.session_detail_payload, session_id=session_id, response=response, db=db, _auth=None, owner_id=owner_id
    )
    response.headers["Cache-Control"] = "no-store"
    try:
        text = await agent_handoff(
            parent_session_id=session_id,
            owner_id=owner_id,
            provider=str(parent.provider or "").strip().lower(),
            origin_device_id=parent.device_id,
            origin_cwd=parent.cwd,
            git_branch=parent.git_branch,
            git_repo=parent.git_repo,
            ancestor_session_ids=_continuation_ancestors(parent),
        )
    except ConsoleTurnUnavailable as exc:
        raise HTTPException(status_code=409, detail={"code": exc.code, "message": str(exc)}) from exc
    return AgentHandoffPreview(text=text, digest=brief_digest(text), estimated_tokens=count_tokens(text))


@router.post(
    "/{session_id}/continuations",
    response_model=SessionContinuationCreateResponse,
    status_code=status.HTTP_201_CREATED,
)
async def create_session_continuation_endpoint(
    session_id: UUID,
    body: SessionContinuationCreateRequest,
    response: Response,
    db: Session | None = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> SessionContinuationCreateResponse:
    """Continue a session on another agent or machine as a linked child Console session."""

    from zerg.services.session_continuation import create_continuation_with_first_turn

    owner_id = int(current_user.id)
    parent = await asyncio.to_thread(
        _sessions_router.session_detail_payload,
        session_id=session_id,
        response=response,
        db=db,
        _auth=None,
        owner_id=owner_id,
    )
    provider = str(parent.provider or "").strip().lower()
    origin_machine_name = (
        parent.capabilities.target_machine_name
        if parent.capabilities is not None and parent.capabilities.target_machine_name
        else parent.device_id
    )
    target_provider = (body.target_provider or provider).strip().lower()
    effort_specified = "effort" in body.model_fields_set
    resolved_effort: str | None = None
    if effort_specified:
        try:
            resolved_effort = resolve_console_effort(target_provider, body.effort, allow_clear=True)
        except ValueError as exc:
            raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=str(exc)) from exc
    try:
        created = await create_continuation_with_first_turn(
            owner_id=owner_id,
            parent_session_id=session_id,
            provider=provider,
            origin_device_id=parent.device_id,
            origin_machine_name=origin_machine_name,
            origin_cwd=parent.cwd,
            origin_git_repo=parent.git_repo,
            origin_git_branch=parent.git_branch,
            origin_project=parent.project,
            summary_title=parent.timeline_title or parent.anchor_title or parent.summary_title,
            has_provider_thread_id=bool(parent.provider_session_id),
            parent_provider_thread_id=parent.provider_session_id,
            parent_last_activity_at=parent.last_activity_at,
            ancestor_session_ids=_continuation_ancestors(parent),
            target_provider=target_provider,
            handoff_digest=body.handoff_digest,
            target_device_id=body.target_device_id,
            target_cwd=body.target_cwd,
            message=body.message,
            client_request_id=body.client_request_id,
            model=body.model,
            effort=resolved_effort,
            effort_specified=effort_specified,
            display_name=body.display_name,
            launch_surface=body.launch_surface,
        )
    except ConsoleTurnConflict as exc:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={
                "code": "idempotency_conflict",
                "message": "This continuation request was already sent with different settings.",
            },
        ) from exc
    except ConsoleTurnUnavailable as exc:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={"code": exc.code, "message": str(exc)},
        ) from exc

    return SessionContinuationCreateResponse(
        session_id=str(created.session_id),
        thread_id=str(created.thread_id),
        turn_id=str(created.turn_id),
        run_id=str(created.run_id) if created.run_id else None,
        state=created.state,
        created=created.created,
        mechanism=created.mechanism,
        target_device_id=created.target_device_id,
        target_machine_name=created.target_machine_name,
        target_cwd=created.target_cwd,
    )


@router.get("/{session_id}/lock")
async def get_session_lock_status(
    session_id: str,
    db: Session = Depends(_catalog_control_db_dependency),
    _current_user=Depends(get_current_browser_route_caller),
) -> SessionLockInfo:
    """Check if a session is currently locked.

    Used by UI to show lock status before attempting to chat.
    """
    lock_scope_id = _lock_scope_id_for_session(db, session_id)
    lock = await session_lock_manager.get_lock_info(lock_scope_id)

    if lock:
        return SessionLockInfo(
            locked=True,
            holder=lock.holder,
            time_remaining_seconds=lock.time_remaining,
            fork_available=True,
        )
    else:
        return SessionLockInfo(
            locked=False,
            fork_available=False,
        )


def _failed_after_delivery(receipt: LiveInputReceiptSnapshot) -> bool:
    # Identity can arrive before ingest. Only the actual transcript row supplies its timestamp.
    return receipt.status == INPUT_STATUS_FAILED and bool(receipt.durable_event_id) and receipt.durable_event_at is not None


def _live_queued_summary(receipt: LiveInputReceiptSnapshot) -> QueuedInputSummary:
    last_error = None
    reason = None
    message = None
    if receipt.error_json:
        try:
            payload = json.loads(receipt.error_json)
            if isinstance(payload, dict):
                code = str(payload.get("code") or "").strip()
                message = str(payload.get("message") or "").strip()
                last_error = f"{code}: {message}" if code and message else (message or code or None)
                reason = str(payload.get("reason") or "").strip() or None
        except Exception:
            last_error = receipt.error_json
    last_error_code = None
    if last_error is not None:
        # A stored `reason` (delivery_expired, max_delivery_attempts) is more
        # exact than the message it rides with; `transient` names no outcome.
        last_error_code = input_failure_code(reason if reason and reason != "transient" else last_error) or input_failure_code(last_error)
    recorded = _failed_after_delivery(receipt)
    return QueuedInputSummary(
        id=receipt.archive_session_input_id,
        live_input_id=receipt.id,
        origin=receipt.origin,
        client_request_id=receipt.client_request_id,
        durable_event_id=receipt.durable_event_id,
        event_at=receipt.durable_event_at,
        text=receipt.text,
        intent=receipt.intent if receipt.intent in VALID_INTENTS else INPUT_INTENT_AUTO,
        status=receipt.status,
        disposition="accepted",
        delivery_status=INPUT_STATUS_DELIVERED if recorded else cast(InputStatus, receipt.status),
        last_error=last_error,
        last_error_code=last_error_code,
        last_error_retryable=not receipt.durable_event_id and input_failure_retryable(last_error_code),
        last_error_message=(
            "The provider recorded this message in the transcript."
            if recorded
            else input_failure_sentence(last_error_code, provider=receipt.provider, detail=message or last_error)
            if last_error is not None
            else None
        ),
        created_at=receipt.created_at,
        attachments=[
            SessionInputAttachmentSummary(**attachment)
            for attachment in served_attachments(receipt.session_id, receipt.client_request_id, list(receipt.attachments), receipt.owner_id)
        ],
        turn=(
            ConsoleTurnReceiptResponse(
                turn_id=str(receipt.turn["turn_id"]),
                receipt_id=receipt.id,
                run_id=str(receipt.turn["run_id"]) if receipt.turn.get("run_id") is not None else None,
                state=str(receipt.turn["state"]),
                origin=str(receipt.turn.get("origin") or "user"),
                is_fresh=receipt.turn.get("is_fresh"),
            )
            if receipt.turn is not None and receipt.turn.get("turn_id")
            else None
        ),
    )


async def _catalog_recent_input_summaries(session_id) -> tuple[list[QueuedInputSummary], int] | None:
    state = await list_recent_live_input_receipts_catalog(session_id=session_id)
    if state is None:
        return None
    receipts, queued_count = state
    return [_live_queued_summary(receipt) for receipt in receipts], queued_count


_UNKNOWN_DELIVERY_CODES = frozenset({"delivery_unknown", "provider_unknown", "provider_delivery_unknown"})


def _delivery_unknown_error(value: object) -> bool:
    """Return whether an error records an ambiguous provider handoff."""
    return _receipt_error_code(value) in _UNKNOWN_DELIVERY_CODES


def _receipt_error_code(value: object) -> str | None:
    """Extract a durable receipt error code without treating prose as state."""
    if not isinstance(value, str):
        return None
    text = value.strip()
    if not text:
        return None
    try:
        payload = json.loads(text)
    except (TypeError, ValueError):
        payload = None
    if isinstance(payload, dict):
        code = payload.get("code") or payload.get("error_code") or payload.get("reason")
        if code:
            return str(code).strip().lower() or None
        message = str(payload.get("message") or "").strip()
        if message:
            text = message
    return text.split(":", 1)[0].strip().lower() or None


def _runtime_draining_error(value: object) -> bool:
    """Return whether a receipt records a known pre-dispatch drain refusal."""
    return _receipt_error_code(value) in {"runtime_draining", "runtime_restarting"}


def _input_error_detail(
    error_code: str,
    message: str,
    *,
    disposition: InputDisposition = "rejected",
    delivery_status: str | None = None,
    client_request_id: str | None = None,
    input_id: int | None = None,
    live_input_id: str | None = None,
    turn: ConsoleTurnReceiptResponse | None = None,
    code_key: str = "error_code",
    provider: str | None = None,
) -> dict[str, Any]:
    # `message` is what a person reads (web and iOS show it verbatim); the layer
    # that failed keeps its own words in `technical_detail` for logs and the CLI.
    plain = input_failure_sentence(error_code, provider=provider, detail=message)
    detail: dict[str, Any] = {
        code_key: error_code,
        "message": plain,
        "disposition": disposition,
        "retryable": input_failure_retryable(error_code),
    }
    if message and message != plain:
        detail["technical_detail"] = message
    if delivery_status is not None:
        detail["delivery_status"] = delivery_status
    if client_request_id is not None:
        detail["client_request_id"] = client_request_id
    if input_id is not None:
        detail["input_id"] = input_id
    if live_input_id is not None:
        detail["live_input_id"] = live_input_id
    if turn is not None:
        detail["turn"] = turn.model_dump(mode="json")
    return detail


def _console_turn_response(turn) -> ConsoleTurnReceiptResponse:
    return ConsoleTurnReceiptResponse(
        turn_id=str(turn.turn_id),
        receipt_id=str(turn.receipt_id) if getattr(turn, "receipt_id", None) is not None else None,
        run_id=str(turn.run_id) if getattr(turn, "run_id", None) is not None else None,
        state=str(turn.state),
        origin=str(getattr(turn, "origin", None) or "user"),
        is_fresh=bool(getattr(turn, "is_fresh", True)),
    )


def _console_turn_outcome(state: str) -> InputOutcome:
    return "sent" if state in {"active", "completed"} else "queued"


def _console_turn_failure(turn, *, client_request_id: str, code_key: str = "error_code") -> HTTPException:
    turn_response = _console_turn_response(turn)
    return HTTPException(
        status_code=INPUT_FAILED_STATUS,
        detail=_input_error_detail(
            getattr(turn, "error_code", None) or "provider_launch_failed",
            getattr(turn, "error", None) or "Console turn failed",
            disposition="accepted",
            delivery_status=str(turn.state),
            client_request_id=client_request_id,
            live_input_id=str(turn.receipt_id) if getattr(turn, "receipt_id", None) is not None else None,
            turn=turn_response,
            code_key=code_key,
        ),
    )


def _augment_receipt_error(
    payload: object,
    *,
    client_request_id: str,
    live_input_id: str,
    disposition: InputDisposition = "accepted",
    delivery_status: str | None = None,
) -> dict[str, Any]:
    detail = dict(payload) if isinstance(payload, dict) else {"message": str(payload)}
    code = detail.get("error_code")
    if isinstance(code, str) and code:
        plain = input_failure_sentence(code, detail=detail.get("message"))
        if detail.get("message") and detail["message"] != plain:
            detail.setdefault("technical_detail", detail["message"])
        detail["message"] = plain
    detail.setdefault("disposition", disposition)
    detail.setdefault("client_request_id", client_request_id)
    detail.setdefault("live_input_id", live_input_id)
    if delivery_status is not None:
        detail.setdefault("delivery_status", delivery_status)
    return detail


async def _set_catalog_live_receipt_error(
    *,
    receipt_id: str,
    source_session,
    owner_id: int,
    text: str,
    intent: InputIntent,
    client_request_id: str,
    delivery_request_id: str,
    error: dict[str, object],
    payload_digest: str | None = None,
) -> bool:
    receipt_error = dict(error)
    if "code" not in receipt_error and receipt_error.get("error_code"):
        receipt_error["code"] = receipt_error["error_code"]
    if "message" not in receipt_error:
        message = receipt_error.get("message") or receipt_error.get("error")
        if message:
            receipt_error["message"] = message
    recorded = await record_live_input_receipt_best_effort(
        owner_id=owner_id,
        session_id=source_session.id,
        provider=str(getattr(source_session, "provider", "") or "unknown"),
        device_id=str(getattr(source_session, "device_id", "") or "").strip() or None,
        thread_id=getattr(source_session, "thread_id", None) or getattr(source_session, "primary_thread_id", None),
        text=text,
        intent=intent,
        status=INPUT_STATUS_DELIVERING,
        client_request_id=client_request_id,
        delivery_request_id=delivery_request_id,
        error=receipt_error,
        payload_digest=payload_digest,
    )
    return recorded == receipt_id


def _can_replay_receipt(receipt: LiveInputReceiptSnapshot) -> bool:
    if receipt.status == INPUT_STATUS_FAILED:
        return _failed_after_delivery(receipt) or _delivery_unknown_error(receipt.error_json)
    return receipt.status in (INPUT_STATUS_DELIVERED, INPUT_STATUS_QUEUED, INPUT_STATUS_DELIVERING)


def _live_receipt_outcome(receipt: LiveInputReceiptSnapshot) -> InputOutcome:
    """Project a receipt into the POST response without upgrading ambiguity."""
    if receipt.status == INPUT_STATUS_DELIVERED or _failed_after_delivery(receipt):
        return "sent"
    if receipt.status == INPUT_STATUS_DELIVERING:
        return "unknown"
    if receipt.status == INPUT_STATUS_FAILED and _delivery_unknown_error(receipt.error_json):
        return "unknown"
    return "queued"


def _recent_input_summaries(source_session, db: Session) -> list[QueuedInputSummary]:
    return []


async def _record_live_input_receipt_for_body(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    client_request_id: str,
    intent: InputIntent,
    status_value: str,
    delivery_request_id: str | None = None,
    enqueue_archive_projection: bool = False,
    error: dict[str, object] | None = None,
    payload_digest: str | None = None,
) -> str | None:
    return await record_live_input_receipt_best_effort(
        owner_id=owner_id,
        session_id=source_session.id,
        provider=str(getattr(source_session, "provider", "") or "unknown"),
        device_id=str(getattr(source_session, "device_id", "") or "").strip() or None,
        thread_id=getattr(source_session, "thread_id", None),
        text=body.text,
        intent=intent,
        status=status_value,
        client_request_id=client_request_id,
        delivery_request_id=delivery_request_id,
        enqueue_archive_projection=enqueue_archive_projection,
        error=error,
        payload_digest=payload_digest,
    )


def _receipt_unpersisted(client_request_id: str) -> HTTPException:
    return HTTPException(
        status_code=503,
        detail=_input_error_detail(
            "input_receipt_unknown",
            "The server could not persist this operation; retry with the same client_request_id.",
            disposition="unknown",
            client_request_id=client_request_id,
        ),
    )


async def _record_input_receipt(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    intent: InputIntent,
    status_value: str,
    delivery_request_id: str | None,
    uploads: InputUploads | None,
    send_lock: tuple[str, str] | None = None,
) -> tuple[str, list[dict]]:
    """Record a new input's durable receipt, with its images stored against it.

    Returns the receipt id and the engine refs of its images. Images are stored
    while the receipt is still ``delivering``, so the queue drain can never see
    a ``queued`` receipt whose images are missing. On failure ``send_lock`` is
    released and an HTTPException says what the client should do.
    """

    client_request_id = body.client_request_id

    async def release_lock() -> None:
        if send_lock is not None:
            await session_lock_manager.release(send_lock[0], send_lock[1])

    if uploads is None:
        receipt_id = await _record_live_input_receipt_for_body(
            source_session=source_session,
            owner_id=owner_id,
            body=body,
            client_request_id=client_request_id,
            intent=intent,
            status_value=status_value,
            delivery_request_id=delivery_request_id,
        )
        if receipt_id is None:
            await release_lock()
            raise _receipt_unpersisted(client_request_id)
        return receipt_id, []

    store_request_id = delivery_request_id or uuid.uuid4().hex
    receipt_id = await _record_live_input_receipt_for_body(
        source_session=source_session,
        owner_id=owner_id,
        body=body,
        client_request_id=client_request_id,
        intent=intent,
        status_value=INPUT_STATUS_DELIVERING,
        delivery_request_id=store_request_id,
        payload_digest=uploads.payload_digest,
    )
    if receipt_id is None:
        await release_lock()
        raise _receipt_unpersisted(client_request_id)
    try:
        refs = await store_input_uploads(uploads, owner_id=owner_id, session_id=source_session.id, receipt_id=receipt_id)
    except Exception as exc:
        await release_lock()
        logger.exception("attachment store failed for session %s", source_session.id)
        rejected = isinstance(exc, ValueError)
        try:
            await _finish_catalog_input_receipt(
                receipt_id=receipt_id,
                delivery_request_id=store_request_id,
                error="attachment store rejected" if rejected else f"attachment store failed: {exc}",
            )
        except HTTPException:
            logger.warning("could not fail receipt %s after attachment store failure", receipt_id)
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST if rejected else status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail=_input_error_detail(
                "attachment_rejected" if rejected else "attachment_store_failed",
                str(exc) if rejected else "failed to store attachments",
                disposition="accepted",
                delivery_status="failed",
                client_request_id=client_request_id,
                live_input_id=receipt_id,
            ),
        ) from exc
    if status_value == INPUT_STATUS_QUEUED:
        await _finish_catalog_input_receipt(
            receipt_id=receipt_id,
            delivery_request_id=store_request_id,
            status_value=INPUT_STATUS_QUEUED,
        )
    return receipt_id, refs


def _live_receipt_response(
    *,
    source_session,
    db: Session,
    receipt: LiveInputReceiptSnapshot,
    recent: list[QueuedInputSummary] | None = None,
) -> SessionInputResponse:
    if recent is None:
        recent = _recent_input_summaries(source_session, db)
    summary = _live_queued_summary(receipt)
    return SessionInputResponse(
        outcome=_live_receipt_outcome(receipt),
        disposition="accepted",
        input_id=receipt.archive_session_input_id,
        live_input_id=receipt.id,
        client_request_id=receipt.client_request_id,
        turn=summary.turn,
        intent=receipt.intent if receipt.intent in VALID_INTENTS else INPUT_INTENT_AUTO,
        queued=recent,
    )


def _steer_refusal_code(result: ManagedLocalSendResult) -> str:
    """The code a refused steer answers with: the adapter's own when it gave
    one (someone typing in the terminal, a turn running), never its sentence."""
    if result.failure_reason in {"turn_active", "input_not_claimed"}:
        return str(result.failure_reason)
    return str(result.error or "steer_failed")


async def _retry_runtime_draining_catalog_input(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    db: Session,
    existing: LiveInputReceiptSnapshot,
    uploads: InputUploads | None = None,
) -> SessionInputResponse:
    """Replay a known pre-dispatch refusal without changing its operation id.

    Images were stored with the first attempt; the replay reads their refs back
    from the catalog, exactly as the queue drain does.
    """
    payload_digest = uploads.payload_digest if uploads is not None else None
    delivery_request_id = str(existing.delivery_request_id or "").strip()
    if not delivery_request_id:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_input_error_detail(
                "input_receipt_unknown",
                "The server could not confirm this operation; retry with the same client_request_id.",
                disposition="unknown",
                client_request_id=body.client_request_id,
            ),
        )
    lock_scope_id = session_lock_scope_id(source_session.id)
    lock = await session_lock_manager.acquire(
        session_id=lock_scope_id,
        holder=delivery_request_id,
        ttl_seconds=300,
    )
    if not lock:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail=_augment_receipt_error(
                {
                    "error_code": "input_dispatch_in_flight",
                    "message": "This input is already being dispatched; retry with the same client_request_id.",
                },
                client_request_id=body.client_request_id,
                live_input_id=existing.id,
                delivery_status=existing.status,
            ),
        )
    try:
        current = await load_live_input_receipt_by_client_request(
            owner_id=owner_id,
            session_id=source_session.id,
            client_request_id=body.client_request_id,
        )
    except LiveInputReceiptUnavailable as exc:
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_input_error_detail(
                "input_receipt_unknown",
                "The server could not confirm this operation; retry with the same client_request_id.",
                disposition="unknown",
                client_request_id=body.client_request_id,
            ),
        ) from exc
    if current is None:
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_input_error_detail(
                "input_receipt_unknown",
                "The server could not confirm this operation; retry with the same client_request_id.",
                disposition="unknown",
                client_request_id=body.client_request_id,
            ),
        )
    if current.payload_digest != payload_digest or current.text != body.text or current.intent != body.intent:
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail=_augment_receipt_error(
                {"error_code": "input_conflict", "reason": "different_payload"},
                client_request_id=body.client_request_id,
                live_input_id=current.id,
                disposition="accepted",
                delivery_status=current.status,
            ),
        )
    if current.status != INPUT_STATUS_DELIVERING or not _runtime_draining_error(current.error_json):
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        if _can_replay_receipt(current):
            state = await _catalog_recent_input_summaries(source_session.id)
            recent = state[0] if state is not None else []
            return _live_receipt_response(source_session=source_session, db=db, receipt=current, recent=recent)
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail=_augment_receipt_error(
                {
                    "error_code": "input_already_rejected",
                    "message": "This input already reached a terminal delivery state.",
                },
                client_request_id=body.client_request_id,
                live_input_id=current.id,
                disposition="accepted",
                delivery_status=current.status,
            ),
        )
    if str(current.delivery_request_id or "").strip() != delivery_request_id:
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_augment_receipt_error(
                {
                    "error_code": "input_receipt_unknown",
                    "message": "The server could not confirm this operation; retry with the same client_request_id.",
                },
                client_request_id=body.client_request_id,
                live_input_id=current.id,
                disposition="unknown",
                delivery_status="unknown",
            ),
        )
    existing = current
    claimed = await _set_catalog_live_receipt_error(
        receipt_id=existing.id,
        source_session=source_session,
        owner_id=owner_id,
        text=body.text,
        intent=body.intent,
        client_request_id=body.client_request_id,
        delivery_request_id=delivery_request_id,
        error={
            "code": "delivery_unknown",
            "message": "Provider dispatch is in flight; do not replay until its outcome is known.",
        },
        payload_digest=payload_digest,
    )
    if not claimed:
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_augment_receipt_error(
                {
                    "error_code": "input_receipt_unknown",
                    "message": "The server could not confirm this operation; retry with the same client_request_id.",
                },
                client_request_id=body.client_request_id,
                live_input_id=existing.id,
                disposition="unknown",
                delivery_status="unknown",
            ),
        )

    async def mark_runtime_draining(payload: dict[str, object]) -> None:
        marked = await _set_catalog_live_receipt_error(
            receipt_id=existing.id,
            source_session=source_session,
            owner_id=owner_id,
            text=body.text,
            intent=body.intent,
            client_request_id=body.client_request_id,
            delivery_request_id=delivery_request_id,
            error=payload,
            payload_digest=payload_digest,
        )
        if not marked:
            await session_lock_manager.release(lock_scope_id, delivery_request_id)
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail=_augment_receipt_error(
                    {
                        "error_code": "input_receipt_unknown",
                        "message": "The server could not confirm this operation; retry with the same client_request_id.",
                    },
                    client_request_id=body.client_request_id,
                    live_input_id=existing.id,
                    disposition="unknown",
                    delivery_status="unknown",
                ),
            )
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail=payload)

    attachments: list[dict] = []
    if payload_digest is not None:
        try:
            attachments = await stored_input_refs(owner_id=owner_id, session_id=source_session.id, receipt_id=existing.id)
        except Exception as exc:
            await session_lock_manager.release(lock_scope_id, delivery_request_id)
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail=_augment_receipt_error(
                    {
                        "error_code": "input_receipt_unknown",
                        "message": "The input's images could not be read; retry with the same client_request_id.",
                    },
                    client_request_id=body.client_request_id,
                    live_input_id=existing.id,
                    disposition="accepted",
                    delivery_status="delivering",
                ),
            ) from exc

    # The transcript event the Machine Agent says the send became, when it knows.
    transcript_event_id: str | None = None
    command: InputCommandResponse | None = None
    if body.intent == INPUT_INTENT_STEER:
        from zerg.services.managed_local_control import steer_text_to_managed_local_session
        from zerg.services.runtime_admission import runtime_admission

        admitted, details = await runtime_admission().try_admit(path="/managed-control-dispatch")
        if not admitted:
            await mark_runtime_draining(
                {
                    "error_code": details.get("code", "runtime_draining"),
                    "error": details.get("message", "Runtime is restarting"),
                    "request_id": delivery_request_id,
                    "runtime_epoch": details.get("runtime_epoch"),
                }
            )
        try:
            result = await steer_text_to_managed_local_session(
                db=db,
                owner_id=owner_id,
                session=source_session,
                text=body.text,
                request_id=delivery_request_id,
                client_request_id=body.client_request_id,
                attachments=attachments or None,
            )
        finally:
            await runtime_admission().release()
            await session_lock_manager.release(lock_scope_id, delivery_request_id)
        if result.failure_reason == "indeterminate":
            error = str(result.error or "steer outcome is unknown")
            await _finish_catalog_input_receipt(
                receipt_id=existing.id,
                delivery_request_id=delivery_request_id,
                error=f"delivery_unknown: {error}",
            )
            raise HTTPException(
                status_code=INPUT_OUTCOME_UNKNOWN_STATUS,
                detail=_augment_receipt_error(
                    {"error_code": "delivery_unknown", "message": error},
                    client_request_id=body.client_request_id,
                    live_input_id=existing.id,
                    disposition="accepted",
                    delivery_status="unknown",
                ),
            )
        if not result.ok:
            await _finish_catalog_input_receipt(
                receipt_id=existing.id,
                delivery_request_id=delivery_request_id,
                error=str(result.error or "steer failed"),
                error_code=_steer_refusal_code(result),
            )
            raise HTTPException(
                status_code=status.HTTP_409_CONFLICT,
                detail=_augment_receipt_error(
                    {"error_code": _steer_refusal_code(result)},
                    client_request_id=body.client_request_id,
                    live_input_id=existing.id,
                    disposition="accepted",
                    delivery_status="failed",
                ),
            )
        transcript_event_id = dispatched_event_id(result.response_data)
    else:
        is_antigravity = str(getattr(source_session, "provider", "") or "").strip().lower() == "antigravity"
        dispatch_response = await _build_managed_local_chat_response(
            source_session=source_session,
            owner_id=owner_id,
            message=body.text,
            request_id=delivery_request_id,
            lock_scope_id=lock_scope_id,
            db=db,
            attachments=attachments or None,
            wait_claimed_secs=ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS if is_antigravity else None,
            rpc_timeout_secs=ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS if is_antigravity else None,
        )
        if int(dispatch_response.status_code) >= 400:
            try:
                payload = json.loads(dispatch_response.body or b"{}")
            except Exception:
                payload = {}
            payload = payload if isinstance(payload, dict) else {}
            if payload.get("error_code") in {"runtime_draining", "runtime_restarting"}:
                await mark_runtime_draining(payload)
            error = str(payload.get("error") or payload.get("message") or "send failed")
            if _delivery_unknown_error(json.dumps(payload)):
                # The provider may have accepted the command.  A terminal
                # receipt with the existing unknown code makes same-ID replay
                # refuse a blind redispatch.
                await _finish_catalog_input_receipt(
                    receipt_id=existing.id,
                    delivery_request_id=delivery_request_id,
                    error=f"delivery_unknown: {error}",
                )
                raise HTTPException(
                    status_code=dispatch_response.status_code,
                    detail=_augment_receipt_error(
                        payload,
                        client_request_id=body.client_request_id,
                        live_input_id=existing.id,
                        disposition="accepted",
                        delivery_status="unknown",
                    ),
                )
            await _finish_catalog_input_receipt(
                receipt_id=existing.id,
                delivery_request_id=delivery_request_id,
                error=error,
                error_code=str(payload.get("error_code") or "send_failed"),
            )
            raise HTTPException(
                status_code=dispatch_response.status_code,
                detail=_augment_receipt_error(
                    payload,
                    client_request_id=body.client_request_id,
                    live_input_id=existing.id,
                    disposition="accepted",
                    delivery_status="failed",
                ),
            )

        transcript_event_id = _dispatched_transcript_event_id(dispatch_response)
        command = dispatched_command(_dispatch_payload(dispatch_response))

    await _finish_catalog_input_receipt(
        receipt_id=existing.id,
        delivery_request_id=delivery_request_id,
        durable_event_id=transcript_event_id,
    )
    return SessionInputResponse(
        outcome="sent",
        input_id=None,
        live_input_id=existing.id,
        client_request_id=body.client_request_id,
        intent=body.intent,
        queued=(await _catalog_recent_input_summaries(source_session.id) or ([], 0))[0],
        command=command,
    )


def _project_live_input_to_archive(
    db: Session,
    *,
    source_session_id,
    owner_id: int,
    text: str,
    intent: InputIntent,
    client_request_id: str,
    delivery_request_id: str,
) -> int:
    return project_session_input_receipt_to_archive(
        db,
        source_session_id=source_session_id,
        owner_id=owner_id,
        text=text,
        intent=intent,
        client_request_id=client_request_id,
        delivery_request_id=delivery_request_id,
    )


async def _finish_catalog_input_receipt(
    *,
    receipt_id: str,
    delivery_request_id: str,
    error: str | None = None,
    error_code: str | None = None,
    status_value: str | None = None,
    durable_event_id: str | None = None,
) -> None:
    # Stored as `<code>: <detail>` so every reader (the served receipt's
    # `last_error_code`, the sentence a person reads) recovers the code.
    if error is not None and error_code and input_failure_code(error) is None:
        error = f"{error_code}: {error}"
    await finish_input_receipt(
        receipt_id=receipt_id,
        delivery_request_id=delivery_request_id,
        status=status_value or ("delivered" if error is None else "failed"),
        error=error,
        durable_event_id=durable_event_id,
    )


def _dispatch_payload(dispatch_response) -> object:
    try:
        return json.loads(dispatch_response.body or b"{}")
    except Exception:  # noqa: BLE001 - an unreadable body carries no identity, never a failure
        return None


def _dispatched_transcript_event_id(dispatch_response) -> str | None:
    """The transcript event a delivered send became, from the dispatch's own response."""

    return dispatched_event_id(_dispatch_payload(dispatch_response))


async def _dispatch_provider_native_send(
    *,
    db: Session,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    client_request_id: str,
    delivery_request_id: str,
    lock_scope_id: str,
    failure_code: str,
    requeue_preconditions: frozenset[str],
    uploads: InputUploads | None = None,
) -> SessionInputResponse:
    """Hand a turn start to a provider that owns the turn it starts.

    Reached only at an observed turn boundary, with the turn-start lock held and no
    older receipt queued. The lock is what makes that true against a racing
    drain or a second send: the drain holds the same lock from claim through
    delivery, so a receipt it has already claimed cannot be overtaken here.
    """

    from zerg.services.managed_control_dispatcher import MANAGED_CONTROL_COMMAND_SEND_TEXT
    from zerg.services.managed_control_dispatcher import dispatch_managed_control_command
    from zerg.services.session_chat_impl import schedule_release_after_send

    dispatched_at = datetime.now(timezone.utc)
    receipt_id, attachments = await _record_input_receipt(
        source_session=source_session,
        owner_id=owner_id,
        body=body,
        intent=body.intent,
        status_value=INPUT_STATUS_DELIVERING,
        delivery_request_id=delivery_request_id,
        uploads=uploads,
        send_lock=(lock_scope_id, delivery_request_id),
    )

    try:
        result = await dispatch_managed_control_command(
            db=db,
            owner_id=owner_id,
            session=source_session,
            timeout_secs=15,
            command_type=MANAGED_CONTROL_COMMAND_SEND_TEXT,
            payload={"text": body.text, **({"attachments": attachments} if attachments else {})},
            request_id=delivery_request_id,
            run_id=None,
        )
    except BaseException:
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise

    data = dict(result.data or {})
    if not result.ok or int(data.get("exit_code", 1)) != 0:
        error = str(result.error or data.get("stderr") or data.get("stdout") or "Provider native send failed")
        if result.failure_reason == "indeterminate":
            # Hold the lock: the drain must not replay a command that may
            # already be running.
            raise HTTPException(
                status_code=INPUT_OUTCOME_UNKNOWN_STATUS,
                detail=_input_error_detail(
                    "delivery_unknown",
                    error,
                    disposition="accepted",
                    delivery_status="unknown",
                    client_request_id=client_request_id,
                    live_input_id=receipt_id,
                ),
            )
        if result.failure_reason in requeue_preconditions:
            # A precondition refusal means the provider channel was not reached;
            # the durable receipt stays owned by the recovery loop. Do not turn
            # a disconnected provider into a terminal failed receipt.
            await _finish_catalog_input_receipt(
                receipt_id=receipt_id,
                delivery_request_id=delivery_request_id,
                error=error,
                status_value=INPUT_STATUS_QUEUED,
            )
            await session_lock_manager.release(lock_scope_id, delivery_request_id)
            return await _queued_input_response(
                source_session=source_session,
                receipt_id=receipt_id,
                client_request_id=client_request_id,
                body=body,
                source="provider_channel_unreached",
            )
        await _finish_catalog_input_receipt(
            receipt_id=receipt_id,
            delivery_request_id=delivery_request_id,
            error=error,
            error_code=failure_code,
        )
        await session_lock_manager.release(lock_scope_id, delivery_request_id)
        # A failed send keeps its images until the attachment TTL: the Retry
        # offered on its receipt re-uploads them.
        raise HTTPException(
            status_code=INPUT_FAILED_STATUS,
            detail=_input_error_detail(
                failure_code,
                error,
                disposition="accepted",
                delivery_status="failed",
                client_request_id=client_request_id,
                live_input_id=receipt_id,
            ),
        )

    await _finish_catalog_input_receipt(
        receipt_id=receipt_id,
        delivery_request_id=delivery_request_id,
        # The session entry Pi's extension read back for this send.
        durable_event_id=dispatched_event_id(data),
    )
    schedule_release_after_send(
        dict(result.data or {}),
        session_id=source_session.id,
        lock_scope_id=lock_scope_id,
        request_id=delivery_request_id,
        dispatched_at=dispatched_at,
    )
    return SessionInputResponse(
        command=dispatched_command(dict(result.data or {})),
        outcome="sent",
        input_id=None,
        live_input_id=receipt_id,
        client_request_id=client_request_id,
        intent=body.intent,
        queued=(await _catalog_recent_input_summaries(source_session.id) or ([], 0))[0],
    )


async def _park_catalog_session_input(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    client_request_id: str,
    send_lock: tuple[str, str] | None = None,
    uploads: InputUploads | None = None,
) -> SessionInputResponse:
    """Record a durable `queued` receipt and let delivery happen at the boundary.

    This is the only way a turn start reaches a target that is already running a
    turn. Handing the text to the provider instead parks it in whatever
    volatile queue that provider keeps for mid-turn input, where it can be
    discarded without ever reaching the model while the receipt reports a
    delivery that happened.

    The recovery loop owns delivery from here (it polls queued receipts every
    few seconds and wakes on the turn-terminal observation), so parking does
    not depend on this request staying alive.
    """

    receipt_id, _attachments = await _record_input_receipt(
        source_session=source_session,
        owner_id=owner_id,
        body=body,
        intent=body.intent,
        status_value=INPUT_STATUS_QUEUED,
        delivery_request_id=None,
        uploads=uploads,
        send_lock=send_lock,
    )
    # The receipt is durable before the ordering lock is given up: a newer turn start
    # that acquires it next must be able to see this message already waiting.
    if send_lock is not None:
        await session_lock_manager.release(send_lock[0], send_lock[1])
    return await _queued_input_response(
        source_session=source_session,
        receipt_id=receipt_id,
        client_request_id=client_request_id,
        body=body,
        source="parked_for_turn_boundary",
    )


async def _queued_input_response(
    *,
    source_session,
    receipt_id: str,
    client_request_id: str,
    body: SessionInputRequest,
    source: str,
) -> SessionInputResponse:
    """Answer a turn start whose durable receipt now waits as `queued`, and say so.

    Only the receipt changed: no runtime, transcript or provider frame follows
    until delivery, so without this wake a viewer on a healthy stream never
    sees another sender's waiting message.
    """
    from zerg.services.session_pubsub import publish_session_input_queued

    publish_session_input_queued(session_id=str(source_session.id), source=source)
    return SessionInputResponse(
        outcome="queued",
        input_id=None,
        live_input_id=receipt_id,
        client_request_id=client_request_id,
        intent=body.intent,
        queued=(await _catalog_recent_input_summaries(source_session.id) or ([], 0))[0],
    )


def _provider_supports_steer(session) -> bool:
    from zerg.provider_contract.managed_provider_contracts import contract_for_provider

    contract = contract_for_provider(getattr(session, "provider", None))
    return bool(contract is not None and contract.steer_active_turn)


def _same_intent(stored: str | None, requested: str) -> bool:
    """A replay of `auto` matches whichever semantic the server applied to it."""
    return requested == INPUT_INTENT_AUTO or stored == requested


def _auto_enters_running_turn(body: SessionInputRequest) -> bool:
    """`auto` means "now": a running turn takes it as a steer.

    The server decides when the message arrives, from its own observation, so a
    client holding stale state cannot turn the user's message into a queue. A
    slash command and a bug report still wait for a turn of their own.
    """
    from zerg.services.slash_input import is_slash_command

    return body.intent == INPUT_INTENT_AUTO and body.report_id is None and not is_slash_command(body.text)


async def _take_turn_start_after_turn_ended(
    *,
    session_id,
    receipt_id: str,
    lock_scope_id: str,
    holder: str,
    steer_sent_at: float,
) -> bool:
    """May an `auto` send whose steer the engine refused with turn_ended start its turn now?

    The engine has just reported that no turn is running, so this is a turn
    boundary, observed more recently than the served state that routed the
    message as a steer (2026-12-03: that state still read "thinking", and the
    parked message waited on it for minutes). The usual turn-start ordering
    still applies: nothing older may be queued or in flight, and the turn-start
    lock is taken. A lock taken before the steer went out belongs to a turn
    start whose turn the engine has now reported ended, so it is taken over;
    one taken after it is a new turn start, and the message waits for the drain.
    """

    state = await _catalog_recent_input_summaries(session_id)
    if state is None or state[1] > 0:
        return False
    if any(item.status == INPUT_STATUS_DELIVERING and item.live_input_id != receipt_id for item in state[0]):
        return False
    if await session_lock_manager.acquire(session_id=lock_scope_id, holder=holder, ttl_seconds=300):
        return True
    held = await session_lock_manager.get_lock_info(lock_scope_id)
    if held is not None:
        if held.acquired_at >= steer_sent_at:
            return False
        logger.info(
            "auto send %s takes over turn-start lock %s held by %s: the engine reported its turn ended",
            receipt_id,
            lock_scope_id,
            held.holder,
        )
        await session_lock_manager.release(lock_scope_id, held.holder)
    return bool(await session_lock_manager.acquire(session_id=lock_scope_id, holder=holder, ttl_seconds=300))


def _steer_receipt_turn(outcome: str, target) -> ConsoleTurnReceiptResponse | None:
    """The turn a steer receipt carries: none when the text entered the running turn.

    A steer that started a new turn instead (OpenCode cannot refuse one once its turn
    ended) says so the way a Send does, by carrying the turn it belongs to. That is how
    the factory's `no_new_turn` already tells a steer from a follow-up.
    """
    from zerg.services.console_turns import STEER_OUTCOME_STARTED_NEW_TURN

    if outcome != STEER_OUTCOME_STARTED_NEW_TURN:
        return None
    return ConsoleTurnReceiptResponse(turn_id=target.turn_id, run_id=target.run_id, state="active", is_fresh=True)


async def _steer_console_session_input(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    db: Session,
    uploads: InputUploads | None = None,
) -> SessionInputResponse:
    """Enter a running Console turn, with a durable receipt like a Helm steer."""
    from zerg.services.console_turns import STEER_OUTCOME_STARTED_NEW_TURN
    from zerg.services.console_turns import console_steer_target
    from zerg.services.console_turns import steer_console_turn

    client_request_id = body.client_request_id
    session_uuid = uuid.UUID(str(source_session.id))
    starts_turn_instead = body.intent == INPUT_INTENT_AUTO

    async def running_turn():
        try:
            return await console_steer_target(owner_id=owner_id, session_id=session_uuid, with_attachments=uploads is not None)
        except ConsoleTurnUnavailable as exc:
            if starts_turn_instead:
                # No turn to enter, or none we can see: the message becomes a
                # turn, which runs after any turn that is in fact running.
                return None
            unknown = exc.code == "catalog_unavailable"
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE if unknown else status.HTTP_409_CONFLICT,
                detail=_input_error_detail(
                    exc.code,
                    str(exc),
                    disposition="unknown" if unknown else "rejected",
                    client_request_id=client_request_id,
                )
                | ({} if unknown else {"retry_with_intent": INPUT_INTENT_FOLLOW_UP}),
            ) from exc

    # `auto` with no running turn is a new turn, whose enqueue owns its own
    # idempotency (catalogd refuses a client_request_id a steer receipt holds).
    target = await running_turn() if starts_turn_instead else None
    if starts_turn_instead and target is None:
        return await _enqueue_console_turn_input(source_session=source_session, owner_id=owner_id, body=body, uploads=uploads)

    try:
        existing = await load_live_input_receipt_by_client_request(
            owner_id=owner_id,
            session_id=source_session.id,
            client_request_id=client_request_id,
        )
    except LiveInputReceiptUnavailable as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_input_error_detail(
                "input_receipt_unknown",
                "The server could not confirm this operation; retry with the same client_request_id.",
                disposition="unknown",
                client_request_id=client_request_id,
            ),
        ) from exc
    if existing is not None:
        if (
            existing.payload_digest != (uploads.payload_digest if uploads is not None else None)
            or existing.text != body.text
            or not _same_intent(existing.intent, body.intent)
        ):
            raise HTTPException(
                status_code=409,
                detail=_augment_receipt_error(
                    {"error_code": "input_conflict", "reason": "different_payload"},
                    client_request_id=client_request_id,
                    live_input_id=existing.id,
                    disposition="accepted",
                    delivery_status=existing.status,
                ),
            )
        state = await _catalog_recent_input_summaries(source_session.id)
        return _live_receipt_response(source_session=source_session, db=db, receipt=existing, recent=state[0] if state else [])

    if target is None:
        target = await running_turn()

    delivery_request_id = uuid.uuid4().hex
    receipt_id, attachments = await _record_input_receipt(
        source_session=source_session,
        owner_id=owner_id,
        body=body,
        intent=INPUT_INTENT_STEER,
        status_value=INPUT_STATUS_DELIVERING,
        delivery_request_id=delivery_request_id,
        uploads=uploads,
    )
    steer = await steer_console_turn(
        target,
        owner_id=owner_id,
        session_id=session_uuid,
        text=body.text,
        client_request_id=client_request_id,
        attachments=attachments or None,
    )
    if steer.failure is None:
        await _finish_catalog_input_receipt(receipt_id=receipt_id, delivery_request_id=delivery_request_id)
        if steer.outcome == STEER_OUTCOME_STARTED_NEW_TURN:
            logger.info(
                "console steer started a new turn: session=%s run=%s provider=%s",
                session_uuid,
                target.run_id,
                target.provider,
            )
        return SessionInputResponse(
            outcome="sent",
            disposition="accepted",
            input_id=None,
            live_input_id=receipt_id,
            client_request_id=client_request_id,
            turn=_steer_receipt_turn(steer.outcome, target),
            intent=INPUT_INTENT_STEER,
            queued=[],
        )
    code, message = steer.failure
    if code == "delivery_unknown":
        await _set_catalog_live_receipt_error(
            receipt_id=receipt_id,
            source_session=source_session,
            owner_id=owner_id,
            text=body.text,
            intent=INPUT_INTENT_STEER,
            client_request_id=client_request_id,
            delivery_request_id=delivery_request_id,
            error={"code": "delivery_unknown", "message": message},
            payload_digest=uploads.payload_digest if uploads is not None else None,
        )
        raise HTTPException(
            status_code=INPUT_OUTCOME_UNKNOWN_STATUS,
            detail=_input_error_detail(
                "delivery_unknown",
                message,
                disposition="accepted",
                delivery_status="unknown",
                client_request_id=client_request_id,
                live_input_id=receipt_id,
            ),
        )
    # The turn finished between the check and the adapter: the client offers
    # "Follow up instead" for exactly this code.
    ended = code in {"turn_ended", "turn_not_steerable"}
    if ended and starts_turn_instead:
        # `auto` was "now", and now there is no turn to enter: start one. The
        # sender wrote one message, so it keeps one receipt under its own
        # client_request_id: the refused steer's receipt (nothing reached the
        # provider) is withdrawn and the turn takes the id. A receipt left
        # behind showed the sender "Not delivered" beside the turn its words
        # started (hosted stranger run, 2026-12-08).
        if attachments:
            await delete_input_uploads(owner_id=owner_id, session_id=source_session.id, receipt_id=receipt_id)
        try:
            withdrawn = await withdraw_refused_steer_receipt_catalog(
                session_id=source_session.id, receipt_id=receipt_id, delivery_request_id=delivery_request_id
            )
        except Exception:  # noqa: BLE001 - a slow catalog falls back to a derived id, never a lost message
            logger.warning("could not withdraw refused steer receipt %s", receipt_id, exc_info=True)
            withdrawn = False
        if withdrawn:
            return await _enqueue_console_turn_input(source_session=source_session, owner_id=owner_id, body=body, uploads=uploads)
        await _finish_catalog_input_receipt(receipt_id=receipt_id, delivery_request_id=delivery_request_id, error="turn_ended")
        turn_body = body.model_copy(update={"client_request_id": f"{client_request_id[:58]}~turn"})
        return await _enqueue_console_turn_input(source_session=source_session, owner_id=owner_id, body=turn_body, uploads=uploads)
    stored_code = "turn_ended" if ended else code
    await _finish_catalog_input_receipt(
        receipt_id=receipt_id, delivery_request_id=delivery_request_id, error=f"{stored_code}: {message}"[:500]
    )
    raise HTTPException(
        status_code=status.HTTP_409_CONFLICT,
        detail=_input_error_detail(
            stored_code,
            message,
            disposition="accepted",
            delivery_status="failed",
            client_request_id=client_request_id,
            live_input_id=receipt_id,
            provider=target.provider,
        )
        | {"retry_with_intent": INPUT_INTENT_FOLLOW_UP},
    )


def _attachments_unsupported(client_request_id: str) -> HTTPException:
    return HTTPException(
        status_code=status.HTTP_409_CONFLICT,
        detail=_input_error_detail(
            "attachments_unsupported",
            "This session's provider does not accept image attachments",
            disposition="rejected",
            client_request_id=client_request_id,
        ),
    )


async def _enqueue_console_turn_input(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    uploads: InputUploads | None,
) -> SessionInputResponse:
    """auto or follow_up on a Console session: enqueue a turn, images included.

    The turn record carries the image refs, so a FIFO or reconnect dispatch
    after a restart still delivers them. A replay with the same
    ``client_request_id`` stores nothing and passes only the digest; catalogd
    compares it against the stored turn and answers with the existing receipt
    or a conflict.
    """
    client_request_id = body.client_request_id
    # Validate request-shape overrides before storing any attachments so a 400
    # never creates or deletes uploaded blobs.
    resolved_effort: str | None = None
    has_effort_override = "effort" in body.model_fields_set or body.effort is not None
    if has_effort_override:
        try:
            resolved_effort = resolve_console_effort(
                str(source_session.provider or ""),
                body.effort,
                allow_clear=True,
            )
        except ValueError as exc:
            raise HTTPException(
                status_code=status.HTTP_400_BAD_REQUEST,
                detail=_input_error_detail(
                    "invalid_effort",
                    str(exc),
                    disposition="rejected",
                    client_request_id=client_request_id,
                ),
            ) from exc
    # A Console turn is started either way; follow_up only says the sender chose to wait.
    console_intent = INPUT_INTENT_FOLLOW_UP if body.intent == INPUT_INTENT_FOLLOW_UP else INPUT_INTENT_AUTO
    group_id: str | None = None
    stored_refs: list[dict] = []

    async def discard_group() -> None:
        nonlocal group_id
        if group_id is not None:
            await delete_input_uploads(owner_id=owner_id, session_id=source_session.id, receipt_id=group_id)
            group_id = None

    existing_receipt = None
    if uploads is not None:
        try:
            existing_receipt = await load_live_input_receipt_by_client_request(
                owner_id=owner_id,
                session_id=source_session.id,
                client_request_id=client_request_id,
            )
        except LiveInputReceiptUnavailable as exc:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail=_input_error_detail(
                    "input_receipt_unknown",
                    "The server could not confirm this operation; retry with the same client_request_id.",
                    disposition="unknown",
                    client_request_id=client_request_id,
                ),
            ) from exc
        if existing_receipt is None:
            group_id = str(uuid.uuid4())
            try:
                stored_refs = await store_input_uploads(
                    uploads, owner_id=owner_id, session_id=source_session.id, receipt_id=group_id, allow_unbound=True
                )
            except Exception as exc:
                group_id = None
                logger.exception("console attachment upload failed for session %s", source_session.id)
                raise HTTPException(
                    status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                    detail=_input_error_detail(
                        "attachment_store_failed",
                        "failed to store attachments",
                        disposition="rejected",
                        client_request_id=client_request_id,
                    ),
                ) from exc
    enqueue_kwargs: dict[str, Any] = {
        "owner_id": owner_id,
        "session_id": uuid.UUID(str(source_session.id)),
        "message": body.text,
        "client_request_id": client_request_id,
        "report_id": body.report_id,
        "intent": console_intent,
    }
    if uploads is not None:
        enqueue_kwargs.update(attachments=stored_refs, attachments_digest=uploads.console_digest, receipt_id=group_id)
    if "model" in body.model_fields_set:
        enqueue_kwargs["model"] = (body.model or "").strip() or None
    elif body.model is not None:
        enqueue_kwargs["model"] = body.model.strip() or None
    if has_effort_override:
        enqueue_kwargs["effort"] = resolved_effort
    if body.async_accept:
        enqueue_kwargs["async_accept"] = True
    try:
        turn = await enqueue_catalog_console_turn(**enqueue_kwargs)
    except ConsoleTurnConflict as exc:
        await discard_group()
        conflict_receipt = existing_receipt
        if conflict_receipt is None:
            try:
                conflict_receipt = await load_live_input_receipt_by_client_request(
                    owner_id=owner_id,
                    session_id=source_session.id,
                    client_request_id=client_request_id,
                )
            except LiveInputReceiptUnavailable:
                conflict_receipt = None
        if conflict_receipt is not None:
            detail = _input_error_detail(
                "idempotency_conflict",
                str(exc),
                disposition="accepted",
                delivery_status=conflict_receipt.status,
                client_request_id=client_request_id,
                live_input_id=conflict_receipt.id,
                turn=_live_queued_summary(conflict_receipt).turn,
            )
        else:
            detail = _input_error_detail("idempotency_conflict", str(exc), disposition="unknown", client_request_id=client_request_id)
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail=detail) from exc
    except ConsoleTurnUnavailable as exc:
        if exc.code == "catalog_unavailable":
            # catalogd may have committed the turn; keep the unbound image group
            # for the reaper and let an idempotent retry recover the operation.
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail=_input_error_detail(exc.code, str(exc), disposition="unknown", client_request_id=client_request_id),
            ) from exc
        await discard_group()
        error_status = status.HTTP_404_NOT_FOUND if exc.code == "report_not_found" else status.HTTP_409_CONFLICT
        raise HTTPException(
            status_code=error_status,
            detail=_input_error_detail(exc.code, str(exc), disposition="rejected", client_request_id=client_request_id),
        ) from exc
    except CatalogUnavailable as exc:
        logger.warning(
            "console input catalog unavailable for session %s (outcome_unknown=%s): %s",
            source_session.id,
            exc.outcome_unknown,
            exc,
        )
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_input_error_detail(
                "catalog_unavailable",
                "Longhouse is briefly busy saving updates; retry with the same client_request_id.",
                disposition="unknown",
                client_request_id=client_request_id,
            ),
        ) from exc
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception("console input outcome unknown for session %s", source_session.id)
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_input_error_detail(
                "input_receipt_unknown",
                "The server could not confirm this operation; retry with the same client_request_id.",
                disposition="unknown",
                client_request_id=client_request_id,
            ),
        ) from exc
    if not getattr(turn, "created", True):
        # Another request won the idempotency race; its turn owns the images.
        await discard_group()
    if turn.state == "cancelled":
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail=_input_error_detail(
                "input_cancelled",
                "This Console input was cancelled.",
                disposition="accepted",
                delivery_status="cancelled",
                client_request_id=client_request_id,
                live_input_id=str(turn.receipt_id) if getattr(turn, "receipt_id", None) is not None else None,
                turn=_console_turn_response(turn),
            ),
        )
    if turn.error and turn.error_code not in {
        "turn_start_ambiguous",
        "turn_start_outcome_unknown",
        "attachment_stage_outcome_unknown",
    }:
        raise _console_turn_failure(turn, client_request_id=client_request_id, code_key="code")
    return SessionInputResponse(
        outcome=_console_turn_outcome(turn.state),
        disposition="accepted",
        input_id=None,
        live_input_id=str(turn.receipt_id) if getattr(turn, "receipt_id", None) is not None else None,
        client_request_id=client_request_id,
        turn=_console_turn_response(turn),
        intent=console_intent,
        queued=[],
    )


async def _create_catalog_session_input_response(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    db: Session,
    uploads: InputUploads | None = None,
) -> SessionInputResponse:
    """The one input path: auto, steer or follow_up, with or without images.

    ``uploads`` are images the multipart route has read and validated. They are
    stored against the input's receipt and delivered with it on every branch:
    a direct send, a parked send the drain replays, a steer, a Console turn.
    """
    if body.report_id is not None and getattr(source_session, "command_family", None) != "console_turn":
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail=_input_error_detail(
                "report_id_unsupported",
                "report_id is only supported for Console sessions",
                disposition="rejected",
                client_request_id=body.client_request_id,
            ),
        )

    if getattr(source_session, "command_family", None) == "console_turn":
        if uploads is not None and not attachments_supported(getattr(source_session, "provider", None), "console"):
            raise _attachments_unsupported(body.client_request_id)
        if body.intent == INPUT_INTENT_STEER or _auto_enters_running_turn(body):
            # A steer enters the running Console turn through its adapter and is
            # never turned into a new turn. `auto` enters it too, and starts a
            # turn when none is running.
            return await _steer_console_session_input(source_session=source_session, owner_id=owner_id, body=body, db=db, uploads=uploads)
        return await _enqueue_console_turn_input(source_session=source_session, owner_id=owner_id, body=body, uploads=uploads)

    if body.intent not in (INPUT_INTENT_AUTO, INPUT_INTENT_FOLLOW_UP, INPUT_INTENT_STEER):
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail=_input_error_detail(
                "invalid_intent",
                f"unknown intent: {body.intent}",
                disposition="rejected",
                client_request_id=body.client_request_id,
            ),
        )
    client_request_id = body.client_request_id
    try:
        _assert_live_session_send_available(db, source_session, owner_id=owner_id)
    except HTTPException as exc:
        detail = exc.detail if isinstance(exc.detail, str) else str(exc.detail)
        raise HTTPException(
            status_code=exc.status_code,
            detail=_input_error_detail(
                "input_rejected",
                detail,
                disposition="rejected",
                client_request_id=client_request_id,
            ),
        ) from exc
    if uploads is not None and not attachments_supported(getattr(source_session, "provider", None), "helm"):
        raise _attachments_unsupported(client_request_id)
    payload_digest = uploads.payload_digest if uploads is not None else None
    try:
        existing = await load_live_input_receipt_by_client_request(
            owner_id=owner_id,
            session_id=source_session.id,
            client_request_id=client_request_id,
        )
    except LiveInputReceiptUnavailable as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=_input_error_detail(
                "input_receipt_unknown",
                "The server could not confirm this operation; retry with the same client_request_id.",
                disposition="unknown",
                client_request_id=client_request_id,
            ),
        ) from exc
    if existing is not None:
        if existing.payload_digest != payload_digest or existing.text != body.text or not _same_intent(existing.intent, body.intent):
            raise HTTPException(
                status_code=409,
                detail=_augment_receipt_error(
                    {"error_code": "input_conflict", "reason": "different_payload"},
                    client_request_id=client_request_id,
                    live_input_id=existing.id,
                    disposition="accepted",
                    delivery_status=existing.status,
                ),
            )
        if existing.status == INPUT_STATUS_DELIVERING and _runtime_draining_error(existing.error_json):
            return await _retry_runtime_draining_catalog_input(
                source_session=source_session,
                owner_id=owner_id,
                body=body,
                db=db,
                existing=existing,
                uploads=uploads,
            )
        if _can_replay_receipt(existing):
            state = await _catalog_recent_input_summaries(source_session.id)
            recent = state[0] if state is not None else []
            return _live_receipt_response(source_session=source_session, db=db, receipt=existing, recent=recent)
        if existing.status in (INPUT_STATUS_FAILED, INPUT_STATUS_CANCELLED):
            raise HTTPException(
                status_code=status.HTTP_409_CONFLICT,
                detail=_input_error_detail(
                    "input_already_rejected",
                    "This submitted input already reached a terminal delivery state.",
                    disposition="accepted",
                    delivery_status=existing.status,
                    client_request_id=client_request_id,
                    live_input_id=existing.id,
                    turn=_live_queued_summary(existing).turn,
                ),
            )

    from zerg.services.live_control_catalog import live_control_session_activity_state
    from zerg.services.session_state_contract import STEERABLE_ACTIVITY_STATES
    from zerg.services.session_state_contract import TURN_START_DISPATCHABLE_ACTIVITY_STATES

    activity_state = await live_control_session_activity_state(source_session.id, owner_id=owner_id)
    at_turn_boundary = activity_state in TURN_START_DISPATCHABLE_ACTIVITY_STATES
    running_turn = activity_state in STEERABLE_ACTIVITY_STATES

    if body.intent == INPUT_INTENT_STEER and _provider_supports_steer(source_session) and not running_turn:
        # A steer means "enter the turn that is running". Longhouse must not
        # quietly turn it into a new turn: that is what a turn start is for, and the
        # difference decides which turn the answer belongs to. Anything other
        # than an observed running turn is refused, including no observation at
        # all. A provider that cannot steer is refused later by its own
        # contract, which gives the more useful answer.
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail=_input_error_detail(
                "steer_requires_active_turn",
                "This session has no active turn to steer; nothing was sent.",
                disposition="rejected",
                client_request_id=client_request_id,
            )
            | {"retry_with_intent": INPUT_INTENT_FOLLOW_UP},
        )

    requested = body
    if running_turn and _provider_supports_steer(source_session) and _auto_enters_running_turn(body):
        # `auto` is "now": the running turn takes it as a steer. If the provider
        # refuses it (the turn ended first), it waits for the boundary instead.
        body = body.model_copy(update={"intent": INPUT_INTENT_STEER})

    # A turn start is dispatched only at an observed turn boundary, because a
    # provider answers a mid-turn send from a queue it holds in memory. `auto`
    # and `follow_up` differ only in whether that boundary is used straight away.
    #
    # turn start is also ordered, and the ordering decision is made under the same
    # per-session lock the drain takes: a receipt the drain has already claimed
    # is no longer "queued", so counting outside that lock would let a newer
    # message overtake the one being delivered, and two direct sends could both
    # see an empty queue.
    delivery_request_id = uuid.uuid4().hex
    lock_scope_id = session_lock_scope_id(source_session.id)
    send_lock_held = False
    if body.intent in {INPUT_INTENT_AUTO, INPUT_INTENT_FOLLOW_UP}:
        send_lock_held = await session_lock_manager.acquire(
            session_id=lock_scope_id,
            holder=delivery_request_id,
            ttl_seconds=300,
        )

    queued_state = await _catalog_recent_input_summaries(source_session.id)
    if queued_state is None:
        if send_lock_held:
            await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise HTTPException(
            status_code=503,
            detail=_input_error_detail(
                "input_receipt_unknown",
                "The server could not confirm the input catalog; retry with the same client_request_id.",
                disposition="unknown",
                client_request_id=client_request_id,
            ),
        )
    older_queued = queued_state[1] > 0
    send_can_dispatch = at_turn_boundary and not older_queued and send_lock_held
    park_for_turn_boundary = body.intent == INPUT_INTENT_AUTO and not send_can_dispatch

    if (
        str(getattr(source_session, "provider", "") or "").strip().lower() == "pi"
        and body.intent in {INPUT_INTENT_AUTO, INPUT_INTENT_FOLLOW_UP}
        and send_can_dispatch
    ):
        # Pi's native send owns the turn it starts, so it is reached only at an
        # observed turn boundary, with the turn-start lock held and nothing older
        # waiting. A turn that started after that observation makes Pi refuse
        # with turn_active, which requeues the receipt; a direct send ahead of
        # a parked receipt would deliver this message out of order.
        return await _dispatch_provider_native_send(
            db=db,
            source_session=source_session,
            owner_id=owner_id,
            body=body,
            client_request_id=client_request_id,
            delivery_request_id=delivery_request_id,
            lock_scope_id=lock_scope_id,
            failure_code="pi_native_send_failed",
            requeue_preconditions=RETRYABLE_SEND_PRECONDITIONS,
            uploads=uploads,
        )

    if (
        str(getattr(source_session, "provider", "") or "").strip().lower() == "omp"
        and body.intent in {INPUT_INTENT_AUTO, INPUT_INTENT_FOLLOW_UP}
        and send_can_dispatch
    ):
        # Reached only at an observed turn boundary, with the turn-start lock held and
        # nothing older waiting. A turn that started after that observation
        # makes the extension refuse with turn_active, which requeues the
        # receipt for the boundary drain; everything else takes the durable
        # receipt path below.
        return await _dispatch_provider_native_send(
            db=db,
            source_session=source_session,
            owner_id=owner_id,
            body=body,
            client_request_id=client_request_id,
            delivery_request_id=delivery_request_id,
            lock_scope_id=lock_scope_id,
            failure_code="omp_native_send_failed",
            requeue_preconditions=RETRYABLE_SEND_PRECONDITIONS,
            uploads=uploads,
        )

    current = queued_state[1]
    if current >= MAX_QUEUED_PER_SESSION:
        if send_lock_held:
            await session_lock_manager.release(lock_scope_id, delivery_request_id)
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail=_input_error_detail(
                "input_queue_full",
                f"Too many queued inputs for this session ({current})",
                disposition="rejected",
                client_request_id=client_request_id,
            ),
        )

    if body.intent == INPUT_INTENT_FOLLOW_UP or park_for_turn_boundary:
        return await _park_catalog_session_input(
            source_session=source_session,
            owner_id=owner_id,
            body=body,
            client_request_id=client_request_id,
            send_lock=(lock_scope_id, delivery_request_id) if send_lock_held else None,
            uploads=uploads,
        )

    receipt_id, attachments = await _record_input_receipt(
        source_session=source_session,
        owner_id=owner_id,
        body=body,
        intent=body.intent,
        status_value=INPUT_STATUS_DELIVERING,
        delivery_request_id=delivery_request_id,
        uploads=uploads,
        send_lock=(lock_scope_id, delivery_request_id) if send_lock_held else None,
    )

    async def _dispatch_and_settle_input() -> SessionInputResponse:
        lock_needs_cleanup = send_lock_held
        receipt_settled = False
        # The transcript event the Machine Agent says the send became, when it knows.
        transcript_event_id: str | None = None
        applied_intent = body.intent
        try:
            send_now = body.intent != INPUT_INTENT_STEER
            if body.intent == INPUT_INTENT_STEER:
                from zerg.services.managed_local_control import MANAGED_LOCAL_STEER_TURN_ENDED
                from zerg.services.managed_local_control import steer_text_to_managed_local_session
                from zerg.services.runtime_admission import runtime_admission

                admitted, details = await runtime_admission().try_admit(path="/managed-control-dispatch")
                if not admitted:
                    payload = {
                        "error_code": details.get("code", "runtime_draining"),
                        "error": details.get("message", "Runtime is restarting"),
                        "request_id": delivery_request_id,
                        "runtime_epoch": details.get("runtime_epoch"),
                    }
                    marked = await _set_catalog_live_receipt_error(
                        receipt_id=receipt_id,
                        source_session=source_session,
                        owner_id=owner_id,
                        text=body.text,
                        intent=body.intent,
                        client_request_id=client_request_id,
                        delivery_request_id=delivery_request_id,
                        error=payload,
                        payload_digest=payload_digest,
                    )
                    receipt_settled = True
                    if not marked:
                        payload = {
                            "error_code": "input_receipt_unknown",
                            "message": "The server could not confirm this operation; retry with the same client_request_id.",
                        }
                    raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail=payload)
                steer_sent_at = time.time()
                try:
                    result = await steer_text_to_managed_local_session(
                        db=db,
                        owner_id=owner_id,
                        session=source_session,
                        text=body.text,
                        request_id=delivery_request_id,
                        client_request_id=client_request_id,
                        attachments=attachments or None,
                    )
                finally:
                    await runtime_admission().release()
                if result.failure_reason == "indeterminate":
                    await _set_catalog_live_receipt_error(
                        receipt_id=receipt_id,
                        source_session=source_session,
                        owner_id=owner_id,
                        text=body.text,
                        intent=body.intent,
                        client_request_id=client_request_id,
                        delivery_request_id=delivery_request_id,
                        error={"code": "delivery_unknown", "message": str(result.error or "steer outcome is unknown")},
                        payload_digest=payload_digest,
                    )
                    receipt_settled = True
                    raise HTTPException(
                        status_code=INPUT_OUTCOME_UNKNOWN_STATUS,
                        detail=_input_error_detail(
                            "delivery_unknown",
                            str(result.error or "steer outcome is unknown"),
                            disposition="accepted",
                            delivery_status="unknown",
                            client_request_id=client_request_id,
                            live_input_id=receipt_id,
                        ),
                    )
                if (
                    not result.ok
                    and requested.intent == INPUT_INTENT_AUTO
                    and result.error == MANAGED_LOCAL_STEER_TURN_ENDED
                    and await _take_turn_start_after_turn_ended(
                        session_id=source_session.id,
                        receipt_id=receipt_id,
                        lock_scope_id=lock_scope_id,
                        holder=delivery_request_id,
                        steer_sent_at=steer_sent_at,
                    )
                ):
                    # The turn ended before the steer arrived, and the engine said so:
                    # `auto` starts the next turn with it now, as a send.
                    send_now = True
                    lock_needs_cleanup = True
                    applied_intent = requested.intent
                elif not result.ok and requested.intent == INPUT_INTENT_AUTO:
                    # A definite refusal: nothing reached the provider. The
                    # message waits for the boundary drain instead of failing.
                    await _finish_catalog_input_receipt(
                        receipt_id=receipt_id,
                        delivery_request_id=delivery_request_id,
                        status_value="queued",
                        error=str(result.error or "steer refused"),
                    )
                    receipt_settled = True
                    return await _queued_input_response(
                        source_session=source_session,
                        receipt_id=receipt_id,
                        client_request_id=client_request_id,
                        body=requested,
                        source="auto_steer_refused",
                    )
                elif not result.ok:
                    await _finish_catalog_input_receipt(
                        receipt_id=receipt_id,
                        delivery_request_id=delivery_request_id,
                        error=str(result.error or "steer failed"),
                        error_code=_steer_refusal_code(result),
                    )
                    receipt_settled = True
                    raise HTTPException(
                        status_code=409,
                        detail=_input_error_detail(
                            _steer_refusal_code(result),
                            str(result.error or "steer failed"),
                            disposition="accepted",
                            delivery_status="failed",
                            client_request_id=client_request_id,
                            live_input_id=receipt_id,
                        ),
                    )
                else:
                    # The row the steer became, where Longhouse chose its id.
                    transcript_event_id = dispatched_event_id(result.response_data)
            if send_now:
                is_antigravity = str(getattr(source_session, "provider", "") or "").strip().lower() == "antigravity"
                try:
                    dispatch_response = await _build_managed_local_chat_response(
                        source_session=source_session,
                        owner_id=owner_id,
                        message=body.text,
                        request_id=delivery_request_id,
                        lock_scope_id=lock_scope_id,
                        db=db,
                        attachments=attachments or None,
                        wait_claimed_secs=ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS if is_antigravity else None,
                        rpc_timeout_secs=ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS if is_antigravity else None,
                    )
                except HTTPException as exc:
                    # Refused before the provider was reached: a definite failure.
                    await session_lock_manager.release(lock_scope_id, delivery_request_id)
                    lock_needs_cleanup = False
                    await _finish_catalog_input_receipt(
                        receipt_id=receipt_id, delivery_request_id=delivery_request_id, error="send_failed: dispatch rejected"
                    )
                    receipt_settled = True
                    raise HTTPException(
                        status_code=exc.status_code,
                        detail=_augment_receipt_error(
                            exc.detail,
                            client_request_id=client_request_id,
                            live_input_id=receipt_id,
                            disposition="accepted",
                            delivery_status="failed",
                        ),
                    ) from exc
                except Exception as exc:
                    # The provider may have taken it: keep the receipt (and its images)
                    # in delivering with an unknown outcome, so a replay cannot redispatch.
                    await session_lock_manager.release(lock_scope_id, delivery_request_id)
                    lock_needs_cleanup = False
                    unknown_error = f"Provider dispatch outcome is unknown: {exc}"[:500]
                    marked = await _set_catalog_live_receipt_error(
                        receipt_id=receipt_id,
                        source_session=source_session,
                        owner_id=owner_id,
                        text=body.text,
                        intent=body.intent,
                        client_request_id=client_request_id,
                        delivery_request_id=delivery_request_id,
                        error={"code": "delivery_unknown", "message": unknown_error},
                        payload_digest=payload_digest,
                    )
                    receipt_settled = True
                    logger.exception("input dispatch outcome unknown for session %s", source_session.id)
                    raise HTTPException(
                        status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                        detail=_augment_receipt_error(
                            {"error_code": "delivery_unknown", "message": unknown_error},
                            client_request_id=client_request_id,
                            live_input_id=receipt_id,
                            disposition="accepted" if marked else "unknown",
                            delivery_status="unknown",
                        ),
                    ) from exc
                # _build_managed_local_chat_response either released the lock on
                # error or handed ownership to _schedule_catalog_lock_release.
                lock_needs_cleanup = False
                if int(dispatch_response.status_code) >= 400:
                    try:
                        payload = json.loads(dispatch_response.body or b"{}")
                    except Exception:
                        payload = {}
                    error = str(payload.get("error") or payload.get("message") or "send failed")
                    if payload.get("error_code") in {"runtime_draining", "runtime_restarting"}:
                        marked = await _set_catalog_live_receipt_error(
                            receipt_id=receipt_id,
                            source_session=source_session,
                            owner_id=owner_id,
                            text=body.text,
                            intent=body.intent,
                            client_request_id=client_request_id,
                            delivery_request_id=delivery_request_id,
                            error=payload,
                            payload_digest=payload_digest,
                        )
                        receipt_settled = True
                        if not marked:
                            payload = _input_error_detail(
                                "input_receipt_unknown",
                                "The server could not confirm this operation; retry with the same client_request_id.",
                                disposition="unknown",
                                client_request_id=client_request_id,
                            )
                        else:
                            payload = _augment_receipt_error(
                                payload,
                                client_request_id=client_request_id,
                                live_input_id=receipt_id,
                                disposition="accepted",
                                delivery_status="delivering",
                            )
                        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail=payload)
                    if _delivery_unknown_error(json.dumps(payload)):
                        # Keep the receipt in delivering: the provider may have
                        # accepted the command, so replay must remain visibly unknown.
                        await _set_catalog_live_receipt_error(
                            receipt_id=receipt_id,
                            source_session=source_session,
                            owner_id=owner_id,
                            text=body.text,
                            intent=body.intent,
                            client_request_id=client_request_id,
                            delivery_request_id=delivery_request_id,
                            error={"code": "delivery_unknown", "message": error},
                            payload_digest=payload_digest,
                        )
                        receipt_settled = True
                        raise HTTPException(
                            status_code=dispatch_response.status_code,
                            detail=_augment_receipt_error(
                                payload,
                                client_request_id=client_request_id,
                                live_input_id=receipt_id,
                                disposition="accepted",
                                delivery_status="unknown",
                            ),
                        )
                    from zerg.services.session_input_queue import managed_control_momentarily_unavailable

                    if (
                        managed_control_momentarily_unavailable(error)
                        or str(payload.get("error_code") or "") in RETRYABLE_SEND_PRECONDITIONS
                    ):
                        # The channel dropped or withdrew an unclaimed inbox file.
                        # Park the input for the drain, which retries queued
                        # receipts and delivers once the machine is ready: late,
                        # never lost, and the sender is told it is queued.
                        await _finish_catalog_input_receipt(
                            receipt_id=receipt_id,
                            delivery_request_id=delivery_request_id,
                            status_value="queued",
                            error=error,
                        )
                        receipt_settled = True
                        return await _queued_input_response(
                            source_session=source_session,
                            receipt_id=receipt_id,
                            client_request_id=client_request_id,
                            body=requested,
                            source="managed_control_momentarily_unavailable",
                        )
                    await _finish_catalog_input_receipt(
                        receipt_id=receipt_id,
                        delivery_request_id=delivery_request_id,
                        error=error,
                        error_code=str(payload.get("error_code") or "send_failed"),
                    )
                    receipt_settled = True
                    raise HTTPException(
                        status_code=dispatch_response.status_code,
                        detail=_augment_receipt_error(
                            payload,
                            client_request_id=client_request_id,
                            live_input_id=receipt_id,
                            disposition="accepted",
                            delivery_status="failed",
                        ),
                    )
                transcript_event_id = _dispatched_transcript_event_id(dispatch_response)

            await _finish_catalog_input_receipt(
                receipt_id=receipt_id,
                delivery_request_id=delivery_request_id,
                durable_event_id=transcript_event_id,
            )
            receipt_settled = True
            return SessionInputResponse(
                outcome="sent",
                input_id=None,
                live_input_id=receipt_id,
                client_request_id=client_request_id,
                intent=applied_intent,
                queued=(await _catalog_recent_input_summaries(source_session.id) or ([], 0))[0],
            )
        except asyncio.CancelledError:
            if lock_needs_cleanup:
                with suppress(Exception):
                    await asyncio.shield(session_lock_manager.release(lock_scope_id, delivery_request_id))
            if not receipt_settled:
                with suppress(Exception):
                    await asyncio.shield(
                        _set_catalog_live_receipt_error(
                            receipt_id=receipt_id,
                            source_session=source_session,
                            owner_id=owner_id,
                            text=body.text,
                            intent=body.intent,
                            client_request_id=client_request_id,
                            delivery_request_id=delivery_request_id,
                            error={
                                "code": "delivery_unknown",
                                "message": "Server dispatch task was cancelled while in flight; check the transcript before resending.",
                            },
                            payload_digest=payload_digest,
                        )
                    )
            raise

    dispatch_task = asyncio.create_task(_dispatch_and_settle_input())
    _track_inflight_input_dispatch(dispatch_task)
    try:
        return await asyncio.wait_for(
            asyncio.shield(dispatch_task),
            timeout=INPUT_ROUTE_WAIT_BUDGET_SECS,
        )
    except TimeoutError:
        if dispatch_task.done():
            return dispatch_task.result()
        recent_state = await _catalog_recent_input_summaries(source_session.id)
        return SessionInputResponse(
            outcome="unknown",
            disposition="accepted",
            input_id=None,
            live_input_id=receipt_id,
            client_request_id=client_request_id,
            intent=body.intent,
            queued=recent_state[0] if recent_state is not None else [],
        )


def _input_conflict(existing: SessionInput, *, reason: InputConflictReason) -> HTTPException:
    return HTTPException(
        status_code=status.HTTP_409_CONFLICT,
        detail={
            "error_code": "input_conflict",
            "existing_input_id": int(existing.id),
            "reason": reason,
        },
    )


def _conflict_for_existing_input(existing: SessionInput) -> HTTPException:
    status_value = str(existing.status or "")
    if status_value == INPUT_STATUS_CANCELLED:
        return HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail=_input_error_detail(
                "input_cancelled",
                "This input was cancelled before delivery.",
                disposition="accepted",
                delivery_status=status_value,
                client_request_id=existing.client_request_id,
                input_id=int(existing.id),
            ),
        )
    if status_value == INPUT_STATUS_FAILED:
        last_error = str(existing.last_error or "").strip()
        error_code = "turn_ended" if last_error == "turn_ended" else "input_failed"
        message = (
            "The active turn already ended. Queue this as the next message instead?"
            if error_code == "turn_ended"
            else last_error or "This submitted input already failed. Edit and send it again."
        )
        return HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail=_input_error_detail(
                error_code,
                message,
                disposition="accepted",
                delivery_status=status_value,
                client_request_id=existing.client_request_id,
                input_id=int(existing.id),
            ),
        )
    return HTTPException(
        status_code=status.HTTP_409_CONFLICT,
        detail={
            "error_code": "input_conflict",
            "message": "This submitted input is not retryable. Edit and send it again.",
        },
    )


def _find_existing_input(
    *,
    source_session,
    owner_id: int,
    client_request_id: str,
    db: Session,
) -> SessionInput | None:
    if not client_request_id:
        return None
    return (
        db.query(SessionInput)
        .filter(
            SessionInput.session_id == source_session.id,
            SessionInput.owner_id == owner_id,
            SessionInput.client_request_id == client_request_id,
        )
        .order_by(SessionInput.id.asc())
        .first()
    )


def _existing_input_response(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    db: Session,
) -> SessionInputResponse | None:
    client_request_id = (body.client_request_id or "").strip()
    if not client_request_id:
        return None
    existing = _find_existing_input(
        source_session=source_session,
        owner_id=owner_id,
        client_request_id=client_request_id,
        db=db,
    )
    if existing is None:
        return None
    if existing.body != body.text:
        raise _input_conflict(existing, reason="different_text")
    is_delivery_unknown = existing.status == INPUT_STATUS_FAILED and _delivery_unknown_error(existing.last_error)
    if existing.status not in (INPUT_STATUS_DELIVERED, INPUT_STATUS_QUEUED, INPUT_STATUS_DELIVERING) and not is_delivery_unknown:
        raise _conflict_for_existing_input(existing)
    recent = _recent_input_summaries(source_session, db)
    outcome: InputOutcome = (
        "sent"
        if existing.status == INPUT_STATUS_DELIVERED
        else "unknown"
        if (existing.status == INPUT_STATUS_DELIVERING or is_delivery_unknown)
        else "queued"
    )
    return SessionInputResponse(
        outcome=outcome,
        input_id=int(existing.id),
        client_request_id=str(existing.client_request_id) if existing.client_request_id is not None else None,
        intent=cast(InputIntent, existing.intent),
        queued=recent,
    )


def _create_session_input_or_existing(
    *,
    db: Session,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    intent: InputIntent,
    status_value: InputStatus,
    client_request_id: str,
    delivery_request_id: str | None = None,
) -> SessionInput | SessionInputResponse:
    try:
        return create_session_input(
            db,
            session_id=source_session.id,
            text=body.text,
            owner_id=owner_id,
            intent=intent,
            status=status_value,
            client_request_id=client_request_id,
            delivery_request_id=delivery_request_id,
        )
    except IntegrityError as exc:
        db.rollback()
        existing = _find_existing_input(
            source_session=source_session,
            owner_id=owner_id,
            client_request_id=client_request_id,
            db=db,
        )
        if existing is not None:
            if existing.body != body.text:
                raise _input_conflict(existing, reason="different_text") from exc
            if existing.status == INPUT_STATUS_FAILED:
                row = retry_failed_input(
                    db,
                    int(existing.id),
                    intent=intent,
                    status=status_value,
                    delivery_request_id=delivery_request_id,
                )
                if row is None:
                    raise _conflict_for_existing_input(existing) from exc
                return row
        if existing_response := _existing_input_response(
            source_session=source_session,
            owner_id=owner_id,
            body=body,
            db=db,
        ):
            return existing_response
        raise


async def _create_session_input_response(
    *,
    source_session,
    owner_id: int,
    body: SessionInputRequest,
    db: Session,
) -> SessionInputResponse:
    return await _create_catalog_session_input_response(
        source_session=source_session,
        owner_id=owner_id,
        body=body,
        db=db,
    )


@router.post("/{session_id}/input", response_model=SessionInputResponse)
async def create_session_input_endpoint(
    session_id: str,
    body: SessionInputRequest,
    db: Session = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> SessionInputResponse:
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    try:
        return await _create_session_input_response(
            source_session=source_session,
            owner_id=current_user.id,
            body=body,
            db=db,
        )
    finally:
        # The owner typed this (web or iOS composer); the machine route below
        # and directed input never stamp. Attempted even when the handler
        # raised after persisting: the stamp is keyed to the receipt, so an
        # input rejected before one existed still stamps nothing.
        stamp_owner_input_soon(source_session.id, owner_id=int(current_user.id), client_request_id=body.client_request_id)


@agents_router.post("/{session_id}/input", response_model=SessionInputResponse)
async def create_session_input_agents_endpoint(
    session_id: str,
    body: SessionInputRequest,
    request: Request,
    db: Session = Depends(_catalog_control_db_dependency),
    device_token: DeviceToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionInputResponse:
    """Machine-facing explicit input path with auto, steer, and follow_up intent."""
    settings = get_settings()
    principal = caller_principal(device_token)
    resolved_device_token = principal if isinstance(principal, DeviceToken) else None
    _authorize_live_send(
        request=request,
        device_token=resolved_device_token,
        auth_disabled=settings.auth_disabled,
    )
    owner_id = _resolve_agents_owner_id(db, resolved_device_token)
    source_session = _load_session_for_continuation(db, session_id, owner_id=owner_id)
    return await _create_session_input_response(
        source_session=source_session,
        owner_id=owner_id,
        body=body,
        db=db,
    )


@router.get("/{session_id}/inputs")
async def list_session_inputs_endpoint(
    session_id: str,
    request: Request,
    response: Response,
    client_request_id: str | None = Query(
        default=None,
        description="Return only the receipt for this client request identity.",
    ),
    db: Session = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
):
    """List inputs or look up one exact server-owned operation.

    With ``client_request_id``, returns [] when no receipt exists or one
    accepted receipt with delivery status and optional Console turn identity.
    Without it, returns queued + recently settled inputs for the chip UI and
    emits a weak ETag for unchanged status/turn state.
    """
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    requested_client_request_id = (client_request_id or "").strip()
    if requested_client_request_id:
        if len(requested_client_request_id) > 64:
            raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="client_request_id is too long")
        try:
            receipt = await load_live_input_receipt_by_client_request(
                owner_id=current_user.id,
                session_id=source_session.id,
                client_request_id=requested_client_request_id,
            )
        except LiveInputReceiptUnavailable as exc:
            raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="Live input catalog is unavailable") from exc
        return [] if receipt is None else [_live_queued_summary(receipt)]
    state = await _catalog_recent_input_summaries(source_session.id)
    if state is None:
        raise HTTPException(status_code=503, detail="Live input catalog is unavailable")
    rows = state[0]

    # Receipt status alone does not describe Console progress: a delivered
    # receipt may remain active while its turn runs. Include turn identity,
    # state and freshness so If-None-Match cannot freeze that evidence.
    hasher = blake2b(digest_size=12)
    for r in rows:
        turn = r.turn
        attachment_state = json.dumps(
            [(item.filename, item.mime_type, item.byte_size) for item in r.attachments],
            separators=(",", ":"),
        )
        value = (
            f"{r.id}:{r.live_input_id}:{r.client_request_id}:{r.durable_event_id}:{r.event_at}:"
            f"{r.status}:{r.disposition}:{r.delivery_status}:"
            f"{turn.turn_id if turn else ''}:{turn.receipt_id if turn else ''}:"
            f"{turn.run_id if turn else ''}:{turn.state if turn else ''}:{turn.is_fresh if turn else ''}:"
            f"{attachment_state}:{r.created_at}:{r.last_error or ''}|"
        )
        hasher.update(value.encode())
    etag = f'W/"inputs-{hasher.hexdigest()}"'

    if request.headers.get("If-None-Match") == etag:
        return Response(status_code=304, headers={"ETag": etag})

    response.headers["ETag"] = etag
    return rows


@router.delete("/{session_id}/inputs/live/{live_input_id}")
async def cancel_live_session_input_endpoint(
    session_id: str,
    live_input_id: str,
    db: Session = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> dict:
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    row = await cancel_live_queued_receipt_catalog(
        session_id=source_session.id,
        receipt_id=live_input_id,
    )
    if row is None:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail="input is no longer queued",
        )
    return {"cancelled": True, "live_input_id": row.id, "input_id": row.archive_session_input_id}


@router.delete("/{session_id}/inputs/{input_id}")
async def cancel_session_input_endpoint(
    session_id: str,
    input_id: int,
    db: Session | None = Depends(_catalog_control_db_dependency),
    current_user: Caller = Depends(get_current_browser_route_caller),
) -> dict:
    source_session = _load_session_for_continuation(db, session_id, owner_id=current_user.id)
    state = await _catalog_recent_input_summaries(source_session.id)
    if state is None:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={
                "code": "input_catalog_unavailable",
                "message": "The live input catalog is temporarily unavailable.",
            },
        )
    match = next((item for item in state[0] if item.id == input_id and item.live_input_id), None)
    if match is None:
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail={
                "code": "queued_input_not_found",
                "message": "Queued input was not found for this session.",
            },
        )
    row = await cancel_live_queued_receipt_catalog(
        session_id=source_session.id,
        receipt_id=match.live_input_id,
    )
    if row is None:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={
                "code": "input_no_longer_queued",
                "message": "Input is no longer queued.",
            },
        )
    return {"cancelled": True, "live_input_id": row.id, "input_id": row.archive_session_input_id}


@router.delete("/{session_id}/lock")
async def force_release_lock(
    session_id: str,
    db: Session = Depends(_catalog_control_db_dependency),
    _current_user=Depends(get_current_browser_route_caller),
) -> dict:
    """Force release a session lock (admin operation).

    Use with caution - may cause issues if a chat is in progress.
    """
    lock_scope_id = _lock_scope_id_for_session(db, session_id)
    released = await session_lock_manager.release(lock_scope_id)
    return {
        "released": released,
        "session_id": session_id,
        "lock_session_id": lock_scope_id,
    }
