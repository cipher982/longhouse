"""Session presence ingest endpoint.

Receives real-time state signals from Claude Code hooks:
  - UserPromptSubmit  → state=thinking
  - PreToolUse        → state=running    (tool_name set)
  - PostToolUse       → state=thinking
  - Stop              → state=idle
  - PermissionRequest → state=blocked    (tool_name set — waiting on that tool)
  - Notification/idle_prompt        → state=needs_user
  - Notification/elicitation_dialog → state=needs_user
  - Notification/permission_prompt  → state=blocked

Canonical runtime: `/api/agents/presence` emits RuntimeEventIngest events.
Each POST normalizes the payload into a phase_signal and feeds it through
`ingest_runtime_events`. In the deployed split store, catalogd is the sole
writer of LiveRuntimeState; isolated tests and local harnesses use the same
reducer against their own canonical LiveRuntimeState table. There is no
archive compatibility-row or presence-cache fallback. The endpoint still
handles auto-resume of snoozed sessions and queued-message delivery.

Auto-resume: only thinking/running signal genuine resumption of work and
auto-resume snoozed sessions. blocked/needs_user are pause states — the
user must come back deliberately.

Authentication: same X-Agents-Token / device token as ingest.
"""

from __future__ import annotations

import logging
import os
import re
from datetime import datetime
from datetime import timezone
from typing import Any
from typing import Literal
from typing import Optional
from uuid import UUID

from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import Request
from fastapi import Response
from fastapi import status
from pydantic import Field
from pydantic import model_validator
from sqlalchemy.orm import Session

from zerg.auth.caller import caller_principal
from zerg.auth.managed_session_tokens import ManagedSessionToken
from zerg.config import get_settings
from zerg.database import catalog_db_dependency
from zerg.database import live_store_configured
from zerg.dependencies.agents_auth import verify_agents_caller
from zerg.dependencies.request_db import no_request_db
from zerg.managed_phase_contract import managed_phase_definitions
from zerg.services.apns_sender import NOTIFICATION_CHANNEL_APNS_IOS
from zerg.services.apns_sender import clear_live_activity_push_stamp
from zerg.services.apns_sender import clear_session_attention_resolution_stamp
from zerg.services.apns_sender import clear_widget_timeline_push_stamp
from zerg.services.apns_sender import prepare_session_attention_push
from zerg.services.apns_sender import prepare_session_attention_resolution_push
from zerg.services.apns_sender import prepare_session_blocked_reminder_push
from zerg.services.apns_sender import prepare_session_live_activity_pushes
from zerg.services.apns_sender import prepare_widget_timeline_push
from zerg.services.apns_sender import record_notification_delivery_result
from zerg.services.apns_sender import rollback_session_attention_push_stamp
from zerg.services.apns_sender import send_session_attention_push
from zerg.services.apns_sender import send_session_attention_resolution_push
from zerg.services.apns_sender import send_session_live_activity_push
from zerg.services.apns_sender import send_widget_timeline_push
from zerg.services.session_runtime import RuntimeEventBatchIngest
from zerg.services.session_runtime import RuntimeEventBatchResult
from zerg.services.session_runtime import RuntimeEventIngest
from zerg.services.session_runtime import coerce_session_uuid
from zerg.services.session_runtime import current_presence_state_for_session
from zerg.services.session_runtime import ingest_runtime_events
from zerg.services.session_runtime import phase_freshness_ms
from zerg.services.session_runtime import runtime_key_for_session
from zerg.services.session_state_contract import SessionDelegationProgress
from zerg.services.write_backpressure import raise_hot_write_backpressure
from zerg.services.write_serializer import WriteQueueTimeoutError
from zerg.services.write_serializer import execute_post_write
from zerg.services.write_serializer import get_write_serializer
from zerg.services.write_serializer import post_write_db_session
from zerg.utils.time import UTCBaseModel

logger = logging.getLogger(__name__)
_catalog_db_dependency = catalog_db_dependency()

router = APIRouter(prefix="/agents", tags=["agents"])

# Presence posts carry raw phases from the managed phase contract; "finished"
# is local-health-only and never posted as presence.
VALID_STATES = frozenset(item.normalized_raw_phase for item in managed_phase_definitions() if not item.local_health_only)
_HOT_PRESENCE_QUEUE_TIMEOUT_SECONDS = 2.0


_settings = get_settings()
_presence_db_dependency = (
    _catalog_db_dependency
    if _settings.testing or os.getenv("TESTING", "").strip().lower() in {"1", "true", "yes", "on"} or not live_store_configured()
    else no_request_db
)


def _source_for_provider_hook(provider: str | None) -> str:
    normalized = re.sub(r"[^a-z0-9_]+", "_", (provider or "claude").strip().lower()).strip("_")
    if not normalized:
        normalized = "claude"
    return f"{normalized[:58]}_hook"


class DelegationTaskIn(UTCBaseModel):
    id: str = Field(min_length=1, max_length=256)
    kind: str = Field(min_length=1, max_length=32)
    status: str = Field(min_length=1, max_length=32)
    description: str | None = Field(default=None, max_length=512)
    internal: bool | None = None
    agent_type: str | None = Field(default=None, max_length=64)
    model: str | None = Field(default=None, max_length=128)
    is_fork: bool | None = None
    parent_agent_id: str | None = Field(default=None, max_length=256)
    spawn_depth: int | None = Field(default=None, ge=0, le=32)
    parent_tool_call_id: str | None = Field(default=None, max_length=256)
    native_child_id: str | None = Field(default=None, max_length=256)
    native_child_source_path: str | None = Field(default=None, max_length=2048)
    registered_at: datetime | None = None
    native_progress: SessionDelegationProgress | None = None
    ended_at: datetime | None = None


class DelegationSnapshotIn(UTCBaseModel):
    """A bounded provider registry with its original observation clock."""

    count: int = Field(default=0, ge=0, le=256)
    kinds: dict[str, int] = Field(default_factory=dict)
    items: list[DelegationTaskIn] | None = Field(default=None, max_length=256)
    recent_items: list[DelegationTaskIn] | None = Field(default=None, max_length=256)
    observed_at: datetime | None = None
    freshness_ms: Optional[int] = None


class DelegationUpdateIn(UTCBaseModel):
    """One native child edge, upserted task, or subagent/teammate sync, never a shell-wiping registry."""

    operation: Literal["observe", "remove", "sync_agents"]
    membership: Literal["existing_exact_link_only", "upsert"] = "existing_exact_link_only"
    item: DelegationTaskIn | None = None
    items: list[DelegationTaskIn] | None = Field(default=None, max_length=256)
    observed_at: datetime
    source_event: Literal[
        "SubagentStart",
        "SubagentStop",
        "PreToolUse",
        "PostToolUse",
        "PostToolUseFailure",
        "TaskCreated",
        "TaskCompleted",
        "ClaudeModState",
    ]
    source_agent_id: str | None = Field(default=None, min_length=1, max_length=256)
    source_agent_type: str | None = Field(default=None, max_length=256)
    source_agent_transcript_path: str | None = Field(default=None, max_length=2048)

    @model_validator(mode="after")
    def _validate_operation_shape(self) -> DelegationUpdateIn:
        if self.operation == "sync_agents":
            if self.source_event != "ClaudeModState":
                raise ValueError("sync_agents requires source_event='ClaudeModState'")
            if self.items is None or self.item is not None:
                raise ValueError("sync_agents requires items and must not include item")
        else:
            if self.source_event == "ClaudeModState":
                raise ValueError("ClaudeModState delegation_update must use operation='sync_agents'")
            if self.item is None or self.items is not None:
                raise ValueError(f"{self.operation} requires item and must not include items")
        return self


class ProviderFailureIn(UTCBaseModel):
    """What the provider said when it failed a turn."""

    error: str = Field(min_length=1, max_length=2000)
    details: Optional[str] = Field(default=None, max_length=2000)
    error_type: Optional[str] = Field(default=None, max_length=64)


class PresenceIn(UTCBaseModel):
    """Payload from a Claude Code hook."""

    session_id: str
    state: str | None = None  # Absent only for independent delegation or metadata evidence.
    tool_name: Optional[str] = None
    cwd: Optional[str] = None
    provider: Optional[str] = "claude"
    occurred_at: Optional[datetime] = None
    dedupe_key: Optional[str] = None
    delegation: Optional[DelegationSnapshotIn] = None
    delegation_update: DelegationUpdateIn | None = None
    # Managed hooks carry the exact provider run generation from the launcher;
    # it is required to bind canonical facts without a timestamp join.
    run_id: Optional[UUID] = None
    # Managed hooks report under the Longhouse session id; the provider-native
    # id rides along so the server can re-bind the alias without waiting for a
    # transcript ship (e.g. after an out-of-band resume rotates the native id).
    provider_session_id: Optional[str] = None
    hook_event_name: Optional[str] = Field(default=None, max_length=64)
    session_usage: Optional[dict[str, Any]] = None
    session_crons: Optional[list[dict[str, Any]]] = None
    permission_mode: Optional[str] = Field(default=None, max_length=64)
    git_branch: Optional[str] = Field(default=None, max_length=256)
    # A turn the provider failed (Claude's StopFailure hook): its words and
    # error type. Some failures (a rejected key) reach Longhouse no other way.
    provider_failure: Optional[ProviderFailureIn] = None


@router.post("/presence", status_code=status.HTTP_204_NO_CONTENT, response_class=Response)
async def upsert_presence(
    payload: PresenceIn,
    request: Request,
    db: Session | None = Depends(_presence_db_dependency),
    _token: object = Depends(verify_agents_caller),
) -> Response:
    """Upsert real-time presence state for a session."""
    if payload.state is not None and payload.state not in VALID_STATES:
        # Silently ignore unknown states rather than erroring hooks
        return Response(status_code=status.HTTP_204_NO_CONTENT)
    cwd_clean = str(payload.cwd or "").strip()
    git_branch_clean = str(payload.git_branch or "").strip()
    permission_mode_clean = str(payload.permission_mode or "").strip()
    hook_event_clean = str(payload.hook_event_name or "").strip()
    has_metadata = any(
        (
            payload.session_usage is not None,
            payload.session_crons is not None,
            payload.provider_failure is not None,
            bool(permission_mode_clean),
            bool(git_branch_clean),
            hook_event_clean == "CwdChanged" and bool(cwd_clean),
        )
    )
    if payload.state is None and payload.delegation is None and payload.delegation_update is None and not has_metadata:
        raise HTTPException(
            status_code=status.HTTP_422_UNPROCESSABLE_ENTITY,
            detail="Presence requires phase, delegation, or metadata evidence",
        )
    managed_principal = caller_principal(_token)
    if isinstance(managed_principal, ManagedSessionToken) and payload.session_id != managed_principal.session_id:
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Managed-session hook scope does not match session",
        )

    if payload.occurred_at is not None:
        now = payload.occurred_at.astimezone(timezone.utc)
    else:
        now = datetime.now(timezone.utc)

    runtime_provider = payload.provider or "claude"
    runtime_key = runtime_key_for_session(runtime_provider, payload.session_id)
    # `blocked` signals sometimes arrive without a tool_name; the reducer
    # preserves the prior active_tool in that case, so we just pass the
    # event's tool_name as-is.
    runtime_tool_name = payload.tool_name if payload.state in {"running", "blocked"} else None
    event_suffix = hook_event_clean or (payload.delegation_update.source_event if payload.delegation_update is not None else "-")
    runtime_dedupe_key = payload.dedupe_key or (
        f"presence:{payload.session_id}:{payload.state}:{event_suffix}:{runtime_tool_name or '-'}:{now.isoformat()}"
    )
    delegation_payload: dict[str, Any] = {}
    if payload.delegation is not None:
        delegation_payload["delegation"] = payload.delegation.model_dump(mode="json", exclude_none=True)
    if payload.delegation_update is not None:
        delegation_payload["delegation_update"] = payload.delegation_update.model_dump(mode="json", exclude_none=True)
    if hook_event_clean:
        delegation_payload["hook_event_name"] = hook_event_clean
    if cwd_clean:
        delegation_payload["cwd"] = cwd_clean
    if git_branch_clean:
        delegation_payload["git_branch"] = git_branch_clean
    if permission_mode_clean:
        delegation_payload["permission_mode"] = permission_mode_clean
    if payload.session_usage is not None:
        delegation_payload["session_usage"] = payload.session_usage
    if payload.session_crons is not None:
        delegation_payload["session_crons"] = payload.session_crons
    if payload.provider_failure is not None:
        delegation_payload["provider_failure"] = payload.provider_failure.model_dump(mode="json", exclude_none=True)
    runtime_event = RuntimeEventIngest(
        runtime_key=runtime_key,
        session_id=coerce_session_uuid(payload.session_id),
        provider=runtime_provider,
        device_id=getattr(_token, "device_id", None),
        source=_source_for_provider_hook(runtime_provider),
        kind="phase_signal" if payload.state is not None else "delegation_signal",
        phase=payload.state,
        tool_name=runtime_tool_name,
        occurred_at=now,
        freshness_ms=phase_freshness_ms(payload.state) if payload.state is not None else None,
        dedupe_key=runtime_dedupe_key,
        run_id=payload.run_id,
        payload=delegation_payload,
    )
    runtime_events = [runtime_event]
    provider_session_id = str(payload.provider_session_id or "").strip()
    if provider_session_id and provider_session_id != payload.session_id and runtime_event.session_id is not None:
        # The canonical reducer consumes binding_signal alias upserts. The
        # stable dedupe key makes repeated managed presence posts free after
        # the first bind.
        runtime_events.append(
            RuntimeEventIngest(
                runtime_key=runtime_key,
                session_id=runtime_event.session_id,
                provider=runtime_provider,
                device_id=getattr(_token, "device_id", None),
                source=_source_for_provider_hook(runtime_provider),
                kind="binding_signal",
                occurred_at=now,
                dedupe_key=f"presence-binding:{payload.session_id}:{provider_session_id}",
                payload={"provider_session_id": provider_session_id},
            )
        )

    _now = now
    session_uuid: UUID | None
    try:
        session_uuid = UUID(payload.session_id)
    except ValueError:
        session_uuid = None

    if live_store_configured():
        from zerg.routers.runtime import apply_runtime_observation_batch

        runtime_response = Response()
        await apply_runtime_observation_batch(
            RuntimeEventBatchIngest(events=runtime_events),
            runtime_response,
            db,
            _token,
            None,
        )
        return Response(status_code=status.HTTP_204_NO_CONTENT, headers=dict(runtime_response.headers))

    assert db is not None
    token_owner_id = getattr(_token, "owner_id", None)
    owner_id = int(token_owner_id) if token_owner_id is not None else None

    def _do_presence_writes(write_db: Session):
        if session_uuid is not None:
            previous_presence_state = current_presence_state_for_session(write_db, session_uuid, now=_now)
        else:
            previous_presence_state = None
        ingest_result: RuntimeEventBatchResult = ingest_runtime_events(write_db, runtime_events)
        canonical_presence_state = (
            current_presence_state_for_session(write_db, session_uuid, now=_now) if session_uuid is not None else None
        )
        attention_push = prepare_session_attention_push(
            write_db,
            owner_id=owner_id,
            session_id=session_uuid,
            previous_state=previous_presence_state,
            current_state=canonical_presence_state,
            occurred_at=_now,
            current_tool_name=runtime_tool_name,
        )
        if attention_push is None:
            attention_push = prepare_session_blocked_reminder_push(
                write_db,
                owner_id=owner_id,
                session_id=session_uuid,
                current_state=canonical_presence_state,
                occurred_at=_now,
                current_tool_name=runtime_tool_name,
            )
        attention_resolution_push = prepare_session_attention_resolution_push(
            write_db,
            owner_id=owner_id,
            session_id=session_uuid,
            previous_state=previous_presence_state,
            current_state=canonical_presence_state,
            occurred_at=_now,
        )
        widget_push = prepare_widget_timeline_push(
            write_db,
            owner_id=owner_id,
            occurred_at=_now,
        )
        live_activity_pushes = prepare_session_live_activity_pushes(
            write_db,
            owner_id=owner_id,
            session_id=session_uuid,
            current_state=canonical_presence_state,
            current_tool_name=runtime_tool_name,
            occurred_at=_now,
        )
        should_publish_runtime_update = runtime_key in ingest_result.updated_runtime_keys
        return (
            canonical_presence_state,
            should_publish_runtime_update,
            attention_push,
            attention_resolution_push,
            widget_push,
            live_activity_pushes,
        )

    ws = get_write_serializer()
    try:
        (
            canonical_presence_state,
            should_publish_runtime_update,
            attention_push,
            attention_resolution_push,
            widget_push,
            live_activity_pushes,
        ) = await ws.execute_after_closing_request_session(
            _do_presence_writes,
            db,
            label="presence",
            queue_timeout_seconds=_HOT_PRESENCE_QUEUE_TIMEOUT_SECONDS,
        )
    except WriteQueueTimeoutError:
        raise_hot_write_backpressure(ws, admission_state="presence_queue_timeout")

    if session_uuid is not None and should_publish_runtime_update:
        from zerg.services.session_pubsub import publish_session_runtime_update

        publish_session_runtime_update(
            session_id=str(session_uuid),
            provider=runtime_event.provider,
            source=runtime_event.source,
        )

    if payload.state is not None and session_uuid is not None and canonical_presence_state in {"idle", "needs_user"}:
        with post_write_db_session(ws, db) as delivery_db:
            from zerg.services.session_input_queue import wake_session_input_queue

            await wake_session_input_queue(
                db_bind=delivery_db.get_bind(),
                session_id=session_uuid,
                reason="presence_runtime_deliverable",
            )
    if attention_push is not None:
        push_sent = False
        try:
            push_sent = await send_session_attention_push(attention_push)
        except Exception:  # pragma: no cover - push send should never fail the hook path
            logger.exception("Failed to send APNs attention push for session %s", attention_push.session_id)

        def _record_attention_result(write_db: Session) -> bool:
            return record_notification_delivery_result(
                write_db,
                event_id=attention_push.notification_event_id,
                channel=NOTIFICATION_CHANNEL_APNS_IOS,
                accepted=push_sent,
                occurred_at=attention_push.occurred_at,
            )

        await execute_post_write(ws, _record_attention_result, db, label="presence-attention-record")
        if not push_sent:

            def _clear_attention_push_stamp(write_db: Session):
                rollback_session_attention_push_stamp(write_db, notification=attention_push)

            await execute_post_write(ws, _clear_attention_push_stamp, db, label="presence-attention-push-clear")
    if attention_resolution_push is not None:
        try:
            resolution_accepted = await send_session_attention_resolution_push(attention_resolution_push)
        except Exception:  # pragma: no cover - push send should never fail the hook path
            logger.exception("Failed to send APNs attention resolution push for session %s", attention_resolution_push.session_id)
        else:
            if not resolution_accepted:

                def _clear_attention_resolution_stamp(write_db: Session) -> bool:
                    return clear_session_attention_resolution_stamp(
                        write_db,
                        session_id=attention_resolution_push.session_id,
                        state=attention_resolution_push.previous_state,
                        attention_push_at=attention_resolution_push.attention_push_at,
                    )

                await execute_post_write(
                    ws,
                    _clear_attention_resolution_stamp,
                    db,
                    label="presence-attention-resolution-clear",
                )
    if widget_push is not None:
        try:
            widget_accepted = await send_widget_timeline_push(widget_push)
        except Exception:  # pragma: no cover - push send should never fail the hook path
            logger.exception("Failed to send APNs widget timeline push for user %s", widget_push.owner_id)
        else:
            if not widget_accepted:

                def _clear_widget_timeline_stamp(write_db: Session) -> bool:
                    return clear_widget_timeline_push_stamp(
                        write_db,
                        owner_id=widget_push.owner_id,
                        state_hash=widget_push.state_hash,
                        previous_state_hash=widget_push.previous_state_hash,
                        previous_push_at=widget_push.previous_push_at,
                    )

                await execute_post_write(ws, _clear_widget_timeline_stamp, db, label="presence-widget-push-clear")
    for live_activity_push in live_activity_pushes:
        try:
            live_activity_accepted = await send_session_live_activity_push(live_activity_push)
        except Exception:  # pragma: no cover - push send should never fail the hook path
            logger.exception(
                "Failed to send APNs Live Activity push for session %s",
                live_activity_push.session_id,
            )
            live_activity_accepted = False
        if not live_activity_accepted:

            def _clear_live_activity_stamp(write_db: Session, push=live_activity_push) -> bool:
                return clear_live_activity_push_stamp(
                    write_db,
                    registration_id=push.registration_id,
                    state_hash=push.state_hash,
                    previous_state_hash=push.previous_state_hash,
                    previous_push_at=push.previous_push_at,
                )

            await execute_post_write(ws, _clear_live_activity_stamp, db, label="presence-live-activity-clear")
    return Response(status_code=status.HTTP_204_NO_CONTENT)
