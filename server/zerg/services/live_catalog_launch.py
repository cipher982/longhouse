"""Live-catalog launch shells that do not open the cold monolith."""

from __future__ import annotations

import json
import logging
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Any
from uuid import UUID
from uuid import uuid4

from sqlalchemy import exists
from sqlalchemy import or_
from sqlalchemy.dialects.sqlite import insert as sqlite_insert
from sqlalchemy.orm import Session

from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.provider_contract.managed_provider_contracts import require_contract_for_provider
from zerg.provider_contract.session_visibility_policy import SessionVisibilityFacts
from zerg.provider_contract.session_visibility_policy import evaluate_origin_visibility
from zerg.services.model_identity import HARNESS_DEFAULT_EFFORT
from zerg.services.model_identity import HARNESS_EFFORT_LEVELS

LIVE_CATALOG_CARD_REVISION = "live-catalog-v1"

logger = logging.getLogger(__name__)


# Console runs every provider in its most permissive mode and has no
# per-session choice: the Machine Agent owns the flags (engine/src/
# console_permission.rs). The stored value only records that posture.
CONSOLE_PERMISSION_MODE = "bypass"


# Reasoning effort Longhouse sets on a Console launch or turn, per harness.
# Claude: `--effort`, Codex: `turn/start.effort`, OMP/Pi: `--thinking`.
# Harnesses with effort baked into model ids (Antigravity, Cursor) resolve
# the variant model id instead of taking an orthogonal effort flag.
CONSOLE_EFFORT_LEVELS: dict[str, tuple[str, ...]] = HARNESS_EFFORT_LEVELS
CONSOLE_EFFORT_DEFAULT: dict[str, str] = HARNESS_DEFAULT_EFFORT
# Only Claude applies a Longhouse-forced default when the caller omits effort;
# Codex, OMP, and Pi preserve their own config default unless effort is chosen.
_FORCED_LAUNCH_EFFORT_DEFAULT: dict[str, str] = {"claude": "high"}


def resolve_console_effort(
    provider: str,
    requested: str | None,
    *,
    allow_clear: bool = False,
) -> str | None:
    """Validate and resolve a Console reasoning effort for a harness."""

    harness = (provider or "").strip().lower()
    levels = CONSOLE_EFFORT_LEVELS.get(harness)
    effort = (requested or "").strip().lower() or None
    if levels is None:
        if effort is not None:
            raise ValueError(f"{harness or provider} Console sessions do not take a reasoning effort")
        return None
    if effort is None:
        if allow_clear:
            return None
        return _FORCED_LAUNCH_EFFORT_DEFAULT.get(harness)
    if effort not in levels:
        raise ValueError(f"effort must be one of: {', '.join(levels)}")
    return effort


def normalize_console_provider_config(provider_config: dict[str, object] | None) -> dict[str, object]:
    """Drop a ``permission_mode`` an older client still sends; Console ignores it."""

    config = dict(provider_config or {})
    config.pop("permission_mode", None)
    return config


def create_live_console_session_shell(db: Session, *, data: dict[str, Any]) -> LiveSessionCatalog:
    """Create an idle Console thread without a run or launch attempt."""

    session_id = str(data["session_id"])
    thread_id = str(data["thread_id"])
    provider = str(data["provider"])
    provider_config = normalize_console_provider_config(data.get("provider_config"))
    permission_mode = CONSOLE_PERMISSION_MODE
    device_id = str(data["device_id"])
    cwd = str(data["cwd"])
    started_at = data["started_at"]
    project = str(data.get("project") or "console")
    display_name = str(data.get("display_name") or "").strip() or None
    inherited_anchor_title = str(data.get("anchor_title") or "").strip() or None
    inherited_anchor_title_source = str(data.get("anchor_title_source") or "").strip() or None
    inherited_summary_title = display_name or str(data.get("summary_title") or "").strip() or inherited_anchor_title
    inherited_first_preview = str(data.get("first_user_message_preview") or "").strip() or None
    launch_actor = str(data.get("launch_actor") or "user").strip().lower()
    launch_surface = str(data.get("launch_surface") or "console").strip().lower()
    environment = "test" if launch_actor == "automation" else "development"
    system_hidden = int(
        evaluate_origin_visibility(
            SessionVisibilityFacts(
                provider=provider,
                project=project,
                environment=environment,
                origin_kind="console",
                launch_actor=launch_actor,
                launch_surface=launch_surface,
                cwd=cwd,
                machine_id=device_id,
            )
        ).system_hidden
    )
    session = db.get(LiveSessionCatalog, session_id)
    if session is None:
        session = LiveSessionCatalog(
            session_id=session_id,
            provider=provider,
            environment=environment,
            project=project,
            device_id=device_id,
            device_name=str(data.get("machine_name") or device_id),
            cwd=cwd,
            git_repo=data.get("git_repo"),
            git_branch=data.get("git_branch"),
            started_at=started_at,
            last_activity_at=started_at,
            user_messages=0,
            assistant_messages=0,
            tool_calls=0,
            summary_title=inherited_summary_title,
            anchor_title=inherited_anchor_title,
            anchor_title_source=inherited_anchor_title_source if inherited_anchor_title else None,
            first_user_message_preview=inherited_first_preview,
            primary_thread_id=thread_id,
            permission_mode=permission_mode,
            permission_mode_source="console_default",
            hidden_from_default_timeline=system_hidden,
            launch_actor=launch_actor,
            launch_surface=launch_surface,
            origin_kind="console",
            created_at=started_at,
            updated_at=started_at,
        )
        db.add(session)
    live_session = db.get(LiveSession, session_id)
    if live_session is None:
        db.add(
            LiveSession(
                session_id=session_id,
                owner_id=str(data["owner_id"]),
                provider=provider,
                device_id=device_id,
                machine_id=device_id,
                state="idle",
                started_at=started_at,
                last_seen_at=started_at,
                updated_at=started_at,
            )
        )
    thread = db.get(LiveSessionThread, thread_id)
    if thread is None:
        db.add(
            LiveSessionThread(
                id=thread_id,
                session_id=session_id,
                provider=provider,
                device_id=device_id,
                cwd=cwd,
                provider_config_json=json.dumps(provider_config, sort_keys=True),
                # A branch records where it came from at create time. The
                # storage-v2 lineage columns do not exist until first ingest, so
                # without this edge a branch would be invisible as a child for
                # its entire first turn -- which is exactly the screen the user
                # is looking at when they start one.
                parent_thread_id=data.get("parent_thread_id") or None,
                parent_session_id=data.get("parent_session_id") or None,
                branch_kind=str(data.get("branch_kind") or "root"),
                is_primary=1,
                created_at=started_at,
                updated_at=started_at,
            )
        )
    card_values = {
        "session_id": session_id,
        "provider": provider,
        "environment": environment,
        "project": project,
        "device_id": device_id,
        "cwd": cwd,
        "started_at": started_at,
        "last_activity_at": started_at,
        "summary_title": inherited_summary_title,
        "first_user_message_preview": inherited_first_preview,
        "user_messages": 0,
        "assistant_messages": 0,
        "tool_calls": 0,
        "transcript_revision": 0,
        "archive_state": "pending",
        "archive_lag_records": 0,
        "origin_kind": "console",
        "hidden_from_default_timeline": system_hidden,
        "launch_actor": launch_actor,
        "launch_surface": launch_surface,
        "derived_state": "idle",
        "derived_revision": "0",
        "parser_revision": LIVE_CATALOG_CARD_REVISION,
        "updated_at": started_at,
    }
    card_insert = sqlite_insert(LiveTimelineCard).values(**card_values)
    db.execute(card_insert.on_conflict_do_nothing(index_elements=[LiveTimelineCard.session_id]))
    db.flush()
    return session


def _upsert_live_thread_alias(
    db: Session,
    *,
    thread_id: str,
    provider: str,
    kind: str,
    value: str | None,
    observed_at: datetime,
) -> None:
    clean = str(value or "").strip()
    if not clean:
        return
    query = db.query(LiveSessionThreadAlias).filter(
        LiveSessionThreadAlias.provider == provider,
        LiveSessionThreadAlias.alias_kind == kind,
        LiveSessionThreadAlias.alias_value == clean,
    )
    if kind != "provider_session_id":
        # Only native session ids are globally unique per provider (routing
        # index); other alias kinds may legitimately repeat across threads.
        query = query.filter(LiveSessionThreadAlias.thread_id == thread_id)
    row = query.order_by(LiveSessionThreadAlias.id.asc()).first()
    if row is None:
        db.add(
            LiveSessionThreadAlias(
                thread_id=thread_id,
                provider=provider,
                alias_kind=kind,
                alias_value=clean,
                first_seen_at=observed_at,
                last_seen_at=observed_at,
            )
        )
    elif row.thread_id == thread_id:
        row.last_seen_at = observed_at
    else:
        # Existing thread keeps the native id; a launch-path insert here would
        # violate ux_live_thread_aliases_provider_session_routing.
        logger.warning(
            "Provider session binding conflict at live launch: provider=%s alias_kind=%s alias_value=%s existing_thread_id=%s requested_thread_id=%s",
            provider,
            kind,
            clean,
            row.thread_id,
            thread_id,
        )


def run_has_fresh_live_signal(
    db: Session,
    *,
    run: LiveSessionRun,
    observed_at: datetime,
    lease_floor: datetime,
) -> bool:
    """Whether an open run has fresh activity/runtime evidence and is not terminal."""

    observed_utc = observed_at.astimezone(timezone.utc).replace(tzinfo=None) if observed_at.tzinfo is not None else observed_at
    lease_floor_utc = lease_floor.astimezone(timezone.utc).replace(tzinfo=None) if lease_floor.tzinfo is not None else lease_floor
    not_terminal = ~exists().where(
        LiveRuntimeState.run_id == str(run.id),
        LiveRuntimeState.terminal_state.is_not(None),
    )
    # Typed activity clocks are live ownership evidence for an open run (even
    # when activity_kind is idle while the run stays open), unless a terminal
    # LiveRuntimeState row has already confirmed this run ended.
    fresh_typed_state = (
        db.query(LiveSessionState.session_id)
        .join(LiveSessionThread, LiveSessionThread.session_id == LiveSessionState.session_id)
        .filter(
            LiveSessionThread.id == str(run.thread_id),
            LiveSessionState.activity_run_id == str(run.id),
            not_terminal,
            or_(
                LiveSessionState.activity_valid_until > observed_utc,
                LiveSessionState.activity_observed_at > lease_floor_utc,
                LiveSessionState.activity_received_at > lease_floor_utc,
                LiveSessionState.activity_asserted_at > lease_floor_utc,
            ),
        )
        .first()
    )
    if fresh_typed_state is not None:
        return True
    fresh_state = (
        db.query(LiveRuntimeState.runtime_key)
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
    return fresh_state is not None


def _run_holds_current_claim(db: Session, *, run: LiveSessionRun, observed_at: datetime) -> bool:
    """Whether an unterminated run still holds a current ownership claim.

    The claim is evidence with a horizon, never the row: an attachment stamped
    inside the control lease, or a runtime state still being signalled or
    asserted. Same rule the resume transaction and the served run axis use.
    """

    from zerg.services.managed_control_state import DEFAULT_MANAGED_CONTROL_LEASE_TTL_MS

    lease_floor = observed_at - timedelta(milliseconds=DEFAULT_MANAGED_CONTROL_LEASE_TTL_MS)
    live_attachment = (
        db.query(LiveSessionConnection.id)
        .filter(
            LiveSessionConnection.run_id == str(run.id),
            LiveSessionConnection.released_at.is_(None),
            LiveSessionConnection.state.in_(("attached", "degraded")),
            LiveSessionConnection.last_health_at.is_not(None),
            LiveSessionConnection.last_health_at > lease_floor,
        )
        .first()
    )
    if live_attachment is not None:
        return True
    return run_has_fresh_live_signal(db, run=run, observed_at=observed_at, lease_floor=lease_floor)


def attach_live_catalog_control(
    db: Session,
    *,
    session_id: UUID | str,
    provider: str,
    device_id: str | None,
    state: str,
    external_name: str | None = None,
    run_id: UUID | str | None = None,
    provider_session_id: str | None = None,
    source_path: str | None = None,
    can_send_input: int | None = None,
    launch_origin: str = "longhouse_spawned",
    force_new_run: bool = False,
    observed_at: datetime | None = None,
) -> LiveSessionConnection | None:
    """Materialize live kernel control from launch/lease evidence.

    Returns None when there is nothing to attach to. Only a caller that names a
    run (launch) or explicitly asks for a fresh one may create one. Lease
    observers call this with no run_id, including on the teardown path that
    marks a vanished lease detached — inventing a run there produced a second,
    never-ending run that outlived the session and permanently unbound every
    activity and control fact from the durable latest run.
    Observers may update the current owner, never transfer its run or connection
    to another device. Only explicit launch/resume evidence selects a new owner.
    """

    now = observed_at or datetime.now(timezone.utc)
    session = db.get(LiveSessionCatalog, str(session_id))
    if session is None or not session.primary_thread_id:
        raise RuntimeError(f"live catalog session/thread missing for control attach: {session_id}")
    thread_id = str(session.primary_thread_id)
    run = None
    if run_id is not None:
        run = db.get(LiveSessionRun, str(run_id))
    observing_request = run_id is None and not force_new_run
    if run is None and not force_new_run:
        run = (
            db.query(LiveSessionRun)
            .filter(
                LiveSessionRun.thread_id == thread_id,
                LiveSessionRun.ended_at.is_(None),
                LiveSessionRun.launch_origin != "console_turn",
            )
            .order_by(LiveSessionRun.started_at.desc(), LiveSessionRun.id.desc())
            .first()
        )
        if run is not None and observing_request and run.host_id not in (None, "", device_id):
            # Ownership check first: a device that does not own the current run
            # never learns anything about it, not even that its claim lapsed.
            raise PermissionError("observer device does not own the current run")
        # An observer reports the owner's state; it may not resurrect a row that
        # holds no current claim. Without this, a machine's detached/missing
        # observation stamped fresh control and thread aliases onto an
        # unterminated run whose lease, activity window and launch attempt had
        # all lapsed, which is exactly how a dead row kept looking owned.
        if (
            run is not None
            and observing_request
            and state not in {"attached", "degraded"}
            and not _run_holds_current_claim(db, run=run, observed_at=now)
        ):
            return None
    if run is not None and str(run.launch_origin or "") == "console_turn":
        # A Helm lease/heartbeat must never attach onto a Console turn run.
        return None
    if run is None and observing_request:
        return None
    if run is None:
        if force_new_run:
            open_runs = (
                db.query(LiveSessionRun)
                .filter(
                    LiveSessionRun.thread_id == thread_id,
                    LiveSessionRun.ended_at.is_(None),
                    LiveSessionRun.launch_origin != "console_turn",
                )
                .all()
            )
            for open_run in open_runs:
                open_run.ended_at = now
                for old_connection in (
                    db.query(LiveSessionConnection)
                    .filter(LiveSessionConnection.run_id == open_run.id, LiveSessionConnection.released_at.is_(None))
                    .all()
                ):
                    old_connection.state = "released"
                    old_connection.released_at = now
        run = LiveSessionRun(
            id=str(run_id or uuid4()),
            thread_id=thread_id,
            provider=provider,
            host_id=device_id,
            cwd=session.cwd,
            launch_origin=launch_origin,
            started_at=now,
        )
        db.add(run)
        db.flush()

    observing = run_id is None and not force_new_run
    if observing and run.host_id not in (None, "", device_id):
        raise PermissionError("observer device does not own the current run")

    contract = require_contract_for_provider(provider)
    if contract.control_plane is None:
        raise ValueError(f"Provider '{provider}' has no managed control plane")
    connection = (
        db.query(LiveSessionConnection)
        .filter(
            LiveSessionConnection.run_id == str(run.id),
            LiveSessionConnection.control_plane == contract.control_plane,
        )
        .first()
    )
    if observing and connection is not None and connection.device_id not in (None, "", device_id):
        raise PermissionError("observer device does not own the current connection")
    if connection is None:
        connection = LiveSessionConnection(
            run_id=str(run.id),
            control_plane=contract.control_plane,
            acquisition_kind="spawned_control",
            acquired_at=now,
        )
        db.add(connection)
    caps = contract.connection_capabilities
    default_send_input = caps["can_send_input"]
    connection.state = state
    connection.external_name = external_name
    connection.device_id = device_id
    connection.can_send_input = default_send_input if can_send_input is None else can_send_input
    connection.can_interrupt = caps["can_interrupt"]
    connection.can_terminate = caps["can_terminate"]
    connection.can_tail_output = caps["can_tail_output"]
    connection.can_resume = caps["can_resume"]
    connection.last_health_at = now
    connection.released_at = now if state in {"released", "ended"} else None
    # Only live control un-ends a session. A detach/release observation is the
    # opposite evidence and must never resurrect one.
    if state not in {"detached", "released", "ended"}:
        session.ended_at = None
    session.updated_at = now
    _upsert_live_thread_alias(
        db,
        thread_id=thread_id,
        provider=provider,
        kind="provider_session_id",
        value=provider_session_id,
        observed_at=now,
    )
    _upsert_live_thread_alias(
        db,
        thread_id=thread_id,
        provider=provider,
        kind="source_path",
        value=source_path,
        observed_at=now,
    )
    db.flush()
    return connection


def create_live_launch_catalog_shell(
    db: Session,
    *,
    session_id: UUID,
    thread_id: UUID,
    run_id: UUID | None,
    owner_id: int,
    provider: str,
    device_id: str,
    device_name: str | None,
    cwd: str,
    project: str,
    git_repo: str | None,
    git_branch: str | None,
    display_name: str | None,
    initial_prompt: str | None,
    execution_lifetime: str,
    client_request_id: str | None,
    command_id: str,
    launch_fingerprint: str | None,
    started_at: datetime,
    expires_at: datetime,
    launch_actor: str | None,
    launch_surface: str | None,
    # No default. A launch knows what approvals it started under, and defaulting
    # here is what recorded every Helm session as bypass: the caller computed
    # `provider_local` and the value was silently replaced on the way to storage.
    permission_mode: str,
    provider_config: dict[str, object] | None = None,
    environment: str = "development",
    origin_kind: str | None = None,
    hidden_from_default_timeline: int = 1,
) -> LiveSessionLaunchAttempt:
    """Create the synchronous launch identity in the live writer transaction."""

    session_key = str(session_id)
    thread_key = str(thread_id)
    run_key = str(run_id) if run_id is not None else None
    hidden_from_default_timeline = int(
        evaluate_origin_visibility(
            SessionVisibilityFacts(
                provider=provider,
                project=project,
                environment=environment,
                origin_kind=origin_kind,
                launch_actor=launch_actor,
                launch_surface=launch_surface,
                cwd=cwd,
                machine_id=device_id,
            )
        ).system_hidden
    )
    session = db.get(LiveSessionCatalog, session_key)
    if session is None:
        session = LiveSessionCatalog(
            session_id=session_key,
            provider=provider,
            environment=environment,
            project=project,
            device_id=device_id,
            device_name=device_name or device_id,
            cwd=cwd,
            git_repo=git_repo,
            git_branch=git_branch,
            started_at=started_at,
            last_activity_at=started_at,
            user_messages=0,
            assistant_messages=0,
            tool_calls=0,
            summary_title=display_name,
            first_user_message_preview=(initial_prompt or "").strip()[:500] or None,
            last_visible_text_preview=(initial_prompt or "").strip()[:500] or None,
            primary_thread_id=thread_key,
            permission_mode=permission_mode,
            permission_mode_source="launch_plan",
            origin_kind=origin_kind,
            hidden_from_default_timeline=hidden_from_default_timeline,
            launch_actor=launch_actor,
            launch_surface=launch_surface,
            created_at=started_at,
            updated_at=started_at,
        )
        db.add(session)
    else:
        session.device_id = device_id
        session.device_name = device_name or device_id
        session.cwd = cwd
        session.project = project
        session.environment = environment
        if origin_kind is not None:
            session.origin_kind = origin_kind
            session.hidden_from_default_timeline = hidden_from_default_timeline
        session.git_repo = git_repo or session.git_repo
        session.git_branch = git_branch or session.git_branch
        session.primary_thread_id = session.primary_thread_id or thread_key
        session.updated_at = started_at

    card_values = {
        "session_id": session_key,
        "provider": provider,
        "environment": environment,
        "project": project,
        "device_id": device_id,
        "cwd": cwd,
        "started_at": started_at,
        "last_activity_at": started_at,
        "summary_title": display_name,
        "first_user_message_preview": (initial_prompt or "").strip()[:500] or None,
        "last_visible_text_preview": (initial_prompt or "").strip()[:500] or None,
        "user_messages": 0,
        "assistant_messages": 0,
        "tool_calls": 0,
        "transcript_revision": 0,
        "archive_state": "pending",
        "archive_lag_records": 0,
        "origin_kind": origin_kind,
        "hidden_from_default_timeline": hidden_from_default_timeline,
        "launch_actor": launch_actor,
        "launch_surface": launch_surface,
        "derived_state": "pending",
        "derived_revision": "0",
        "parser_revision": LIVE_CATALOG_CARD_REVISION,
        "updated_at": started_at,
    }
    card_insert = sqlite_insert(LiveTimelineCard).values(**card_values)
    db.execute(
        card_insert.on_conflict_do_update(
            index_elements=[LiveTimelineCard.session_id],
            set_={
                key: getattr(card_insert.excluded, key) for key in card_values if key not in {"session_id", "hidden_from_default_timeline"}
            },
        )
    )

    thread = db.get(LiveSessionThread, thread_key)
    if thread is None:
        db.add(
            LiveSessionThread(
                id=thread_key,
                session_id=session_key,
                provider=provider,
                device_id=device_id,
                cwd=cwd,
                provider_config_json=json.dumps(provider_config, sort_keys=True),
                branch_kind="root",
                is_primary=1,
                created_at=started_at,
                updated_at=started_at,
            )
        )
    else:
        # Replayed/older launches may have created the thread without an
        # execution target; converge so Console dispatch can route this session
        # (mirrors bind_thread_execution_target in the archive outbox).
        thread.device_id = thread.device_id or device_id
        thread.cwd = thread.cwd or cwd
        if not thread.provider_config_json:
            thread.provider_config_json = json.dumps(provider_config, sort_keys=True)
        thread.updated_at = started_at

    if run_key is not None and db.get(LiveSessionRun, run_key) is None:
        db.add(
            LiveSessionRun(
                id=run_key,
                thread_id=thread_key,
                provider=provider,
                host_id=device_id,
                cwd=cwd,
                launch_origin="longhouse_spawned",
                started_at=started_at,
            )
        )

    attempt = db.query(LiveSessionLaunchAttempt).filter(LiveSessionLaunchAttempt.command_id == command_id).one_or_none()
    if attempt is None:
        attempt = LiveSessionLaunchAttempt(
            session_id=session_key,
            thread_id=thread_key,
            run_id=run_key,
            provider=provider,
            host_id=device_id,
            owner_id=owner_id,
            execution_lifetime=execution_lifetime,
            client_request_id=client_request_id,
            command_id=command_id,
            launch_fingerprint=launch_fingerprint,
            state="pending",
            expires_at=expires_at,
            created_at=started_at,
            updated_at=started_at,
        )
        db.add(attempt)
    db.flush()
    return attempt


def update_live_launch_catalog_outcome(
    db: Session,
    *,
    session_id: UUID,
    command_id: str,
    state: str,
    error_code: str | None = None,
    error_message: str | None = None,
    now: datetime | None = None,
) -> LiveSessionLaunchAttempt:
    observed_at = now or datetime.now(timezone.utc)
    attempt = db.query(LiveSessionLaunchAttempt).filter(LiveSessionLaunchAttempt.command_id == command_id).one_or_none()
    if attempt is None:
        raise RuntimeError(f"live launch attempt missing for command {command_id}")
    terminal = state in {"adopted", "failed", "abandoned"}
    attempt.state = state
    attempt.error_code = error_code
    attempt.error_message = error_message
    attempt.expires_at = None if terminal else attempt.expires_at
    attempt.updated_at = observed_at

    session = db.get(LiveSessionCatalog, str(session_id))
    if session is not None:
        session.last_activity_at = observed_at
        session.updated_at = observed_at
        if state == "failed":
            session.ended_at = observed_at
    card = db.get(LiveTimelineCard, str(session_id))
    if card is not None:
        card.last_activity_at = observed_at
        card.updated_at = observed_at
    db.flush()
    return attempt


def live_launch_result(attempt: LiveSessionLaunchAttempt) -> dict[str, Any]:
    state = str(attempt.state or "pending")
    projected_state = {
        "failed": "launch_failed",
        "abandoned": "launch_orphaned",
        "adopted": "live",
        "dispatched": "launching_unknown",
    }.get(state, "launching")
    from zerg.services.session_launch_lifecycle import format_launch_error_message
    from zerg.services.session_launch_lifecycle import normalize_launch_error_code

    error_code = normalize_launch_error_code(attempt.error_code) if attempt.error_code is not None else None
    return {
        "session_id": UUID(str(attempt.session_id)),
        "launch_state": projected_state,
        "execution_lifetime": str(attempt.execution_lifetime or "live_control"),
        "launch_error_code": error_code,
        "launch_error_message": format_launch_error_message(error_code, attempt.error_message),
    }
