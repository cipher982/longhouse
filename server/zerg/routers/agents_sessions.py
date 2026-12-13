"""Agents API — session CRUD, listing, and export endpoints."""

import asyncio
import json
import logging
from datetime import date as date_type
from datetime import datetime
from datetime import timezone
from typing import Any
from typing import Literal
from typing import Optional
from uuid import UUID

from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import Query
from fastapi import Request
from fastapi import Response
from fastapi import status
from pydantic import Field
from pydantic import ValidationError
from sqlalchemy.orm import Session
from sse_starlette.sse import EventSourceResponse

from zerg.auth.caller import caller_principal
from zerg.auth.managed_session_tokens import ManagedSessionToken
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.database import catalog_db_dependency
from zerg.database import get_db
from zerg.dependencies.agents_auth import owner_id_from_caller
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.agents_auth import verify_agents_caller
from zerg.dependencies.request_db import no_request_db
from zerg.middleware.request_timeout import ARCHIVE_READ_TIMEOUT_SECONDS
from zerg.models.device_token import DeviceToken
from zerg.routers.agents_search import read_search_coverage
from zerg.routers.agents_search import search_sessions
from zerg.routers.backpressure import catalog_backpressure_headers
from zerg.routers.backpressure import catalog_read_unavailable
from zerg.services.archive_transcript import ArchiveTranscriptUnavailable
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.catalog_read_gateway import canonical_timeline_snapshot
from zerg.services.catalog_read_gateway import resolve_session_alias
from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.console_sessions import create_empty_console_session
from zerg.services.console_turns import ConsoleTurnConflict
from zerg.services.console_turns import ConsoleTurnUnavailable
from zerg.services.console_turns import enqueue_catalog_console_turn
from zerg.services.directed_input_envelope import provider_supports_coordination_tools
from zerg.services.directed_input_envelope import provider_supports_live_directed_input
from zerg.services.directed_input_envelope import render_directed_input_envelope
from zerg.services.input_failure_copy import INPUT_FAILED_STATUS
from zerg.services.input_failure_copy import INPUT_OUTCOME_UNKNOWN_STATUS
from zerg.services.input_failure_copy import provider_sign_in_notice
from zerg.services.live_catalog_timeline import list_live_catalog_sessions
from zerg.services.live_catalog_timeline import read_live_catalog_session
from zerg.services.live_catalog_timeline import stream_live_catalog_machine_sessions
from zerg.services.machine_control_channel import capability_ready
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.machines_directory import provider_not_ready_detail
from zerg.services.raw_object_workers import RawObjectWorkerError
from zerg.services.raw_object_workers import get_raw_object_worker_pool
from zerg.services.searchd_supervisor import get_searchd_client
from zerg.services.session_archive import SessionArchiveBundleResponse
from zerg.services.session_archive import SessionArchiveManifestResponse
from zerg.services.session_archive import build_storage_v2_archive_bundle
from zerg.services.session_archive import build_storage_v2_archive_manifest
from zerg.services.session_chat_impl import _resolve_agents_owner_id
from zerg.services.session_coordination import project_storage_v2_wall
from zerg.services.session_listing import SessionListingError
from zerg.services.session_listing import SessionListParams
from zerg.services.session_listing import resolve_search_days_back
from zerg.services.session_listing import validate_managed_hook_scope
from zerg.services.session_resume import SessionResumeIntentResponse
from zerg.services.session_resume import build_session_resume_intent
from zerg.services.session_views import EventsListResponse
from zerg.services.session_views import MachineSearchCoverage
from zerg.services.session_views import MachineSessionResponse
from zerg.services.session_views import MachineSessionsListResponse
from zerg.services.session_views import SessionConfigResponse
from zerg.services.session_views import SessionConfigUpdateRequest
from zerg.services.session_views import SessionEventBodiesResponse
from zerg.services.session_views import SessionPreferencesResponse
from zerg.services.session_views import SessionPreferencesUpdateRequest
from zerg.services.session_views import SessionProjectionResponse
from zerg.services.session_views import SessionResponse
from zerg.services.session_views import SessionsListResponse
from zerg.services.session_views import SessionThreadResponse
from zerg.services.session_views import SessionTurnIndexResponse
from zerg.services.session_views import SessionWorkspaceResponse
from zerg.services.session_views import StartupContextItemResponse
from zerg.services.session_views import StartupContextResponse
from zerg.services.session_views import WallResponse
from zerg.services.session_views import normalize_utc_datetime
from zerg.services.session_views import project_machine_session
from zerg.services.startup_context import STARTUP_CONTEXT_DEFAULT_DAYS_BACK
from zerg.services.startup_context import STARTUP_CONTEXT_DEFAULT_LIMIT
from zerg.services.startup_context import STARTUP_CONTEXT_MAX_DAYS_BACK
from zerg.services.startup_context import STARTUP_CONTEXT_MAX_LIMIT
from zerg.services.startup_context import load_startup_context_items
from zerg.services.startup_context import render_startup_context
from zerg.services.storage_v2_export import build_storage_v2_raw_export
from zerg.services.storage_v2_turn_index import read_session_turn_index
from zerg.services.storage_v2_workspace import build_storage_v2_projection
from zerg.services.storage_v2_workspace import build_storage_v2_workspace
from zerg.services.storage_v2_workspace import read_storage_v2_event_bodies
from zerg.services.timeline_session_listing import TimelineSessionListParams
from zerg.services.worklog_day_export import WorklogDayExportResponse
from zerg.services.worklog_day_export import WorklogV2Error
from zerg.services.worklog_day_export import build_worklog_day_export_v2
from zerg.storage_v2.contracts import RawExportCursor
from zerg.storage_v2.contracts import decode_raw_export_cursor_token
from zerg.storage_v2.contracts import raw_export_cursor_token
from zerg.storage_v2.raw_objects import RawObjectCorruptError
from zerg.utils.server_timing import ServerTimingRecorder
from zerg.utils.time import UTCBaseModel

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/agents", tags=["agents"])
_catalog_db_dependency = catalog_db_dependency()


VALID_USER_STATES = {"active", "parked", "snoozed", "archived"}
_CURRENT_SESSION_HEADER = "X-Longhouse-Session-Id"
_DIRECTED_INPUT_MAX_CHARS = 4000


class ConsoleTurnCreate(UTCBaseModel):
    message: str
    client_request_id: str
    model: str | None = None
    effort: str | None = None


class ConsoleTurnCreateResponse(UTCBaseModel):
    turn_id: int | UUID
    run_id: UUID | None = None
    state: str
    origin: Literal["user", "wake"] = "user"
    created: bool


class ConsoleSessionCreate(UTCBaseModel):
    device_id: str
    provider: str
    cwd: str
    project: str | None = None
    display_name: str | None = None
    model: str | None = None
    effort: str | None = None
    launch_surface: str = "api"


class ConsoleSessionCreateResponse(UTCBaseModel):
    session_id: UUID
    thread_id: UUID
    created: bool


def _no_viewer_owner_id() -> int | None:
    return None


def _session_preferences_owner_id(
    db: Session | None = Depends(no_request_db),
    auth: object = Depends(verify_agents_caller),
) -> int:
    """Owner every preference write is scoped to.

    The machine credential is owner-bound; reading it here is what stops a
    device token from writing preferences on another owner's session. The
    browser twins in ``routers/timeline.py`` call these handlers directly and
    pass the signed-in user's id in place of this dependency.
    """

    return _resolve_agents_owner_id(db, auth)


session_detail_db_dependency = get_db if _catalog_db_dependency is get_db else no_request_db


@router.get("/sessions/stream")
async def stream_agent_sessions(
    request: Request,
    device_id: str | None = Query(None, description="Filter by device ID"),
    days_back: int = Query(14, ge=1, le=90),
    limit: int = Query(40, ge=1, le=100),
    skip_initial_replay: bool = Query(False),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> EventSourceResponse:
    """Stream the canonical session projection to machine clients.

    The initial replay is the cold-start snapshot. After that, commit-driven
    upsert/remove events are the hot path; reconnecting performs a new replay.
    """

    params = TimelineSessionListParams(
        project=None,
        provider=None,
        environment=None,
        device_id=device_id,
        days_back=days_back,
        query=None,
        limit=limit,
        offset=0,
        sort=None,
        hide_autonomous=True,
        include_test=False,
        include_automation=False,
        context_mode="forensic",
    )
    owner_id = _resolve_agents_owner_id(None, _auth)
    stream = stream_live_catalog_machine_sessions(
        request,
        params=params,
        skip_initial_replay=skip_initial_replay,
        owner_id=owner_id,
    )
    response = EventSourceResponse(stream)
    response.headers["X-Limit-Cap"] = "100"
    return response


@router.get("/worklog/day", response_model=WorklogDayExportResponse)
async def export_worklog_day(
    response: Response = None,
    date: date_type = Query(..., description="Digest day in the supplied timezone, YYYY-MM-DD"),
    timezone_name: str = Query("America/New_York", alias="timezone", description="IANA timezone for day boundaries"),
    include_test: bool = Query(False, description="Include test/e2e sessions"),
    db: Session | None = Depends(session_detail_db_dependency),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> WorklogDayExportResponse:
    """Return one day of session messages for machine worklog consumers."""
    timing = ServerTimingRecorder(surface="worklog")
    try:
        owner_id = owner_id_from_caller(_auth)
        catalog = get_catalogd_client()
        search = get_searchd_client()
        if catalog is None or search is None:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={
                    "code": "worklog_projection_unavailable",
                    "message": "The derived worklog projection is temporarily unavailable.",
                },
            )
        with timing.span("worklog_projection"):
            result = await build_worklog_day_export_v2(
                catalog=catalog,
                search=search,
                owner_id=str(owner_id),
                day=date,
                timezone_name=timezone_name,
                include_test=include_test,
            )
        timing.apply(response)
        return result
    except ValueError as exc:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=str(exc)) from exc
    except WorklogV2Error as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={"code": exc.code, "message": str(exc)},
        ) from exc
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        reason = exc.code if isinstance(exc, CatalogRemoteError) else "search_unavailable"
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={
                "code": "worklog_projection_unavailable",
                "message": "The derived worklog projection is temporarily unavailable.",
                "reason": reason,
            },
        ) from exc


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


def _resolve_directed_input_actor(
    *,
    db: Session | None,
    request: Request,
    token: object | None,
):
    token = caller_principal(token)
    if not isinstance(token, ManagedSessionToken) or token.scope != "coordination":
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Directed input requires session-scoped coordination authority",
        )
    header_session_id = _parse_current_session_header(request)
    try:
        resolved_session_id = UUID(token.session_id)
    except ValueError as exc:
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Authenticated session context is invalid",
        ) from exc
    if header_session_id is not None and header_session_id != resolved_session_id:
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Authenticated session context does not match request header",
        )

    from zerg.services.live_control_catalog import load_live_control_session_snapshot

    try:
        session = load_live_control_session_snapshot(
            resolved_session_id,
            owner_id=int(token.owner_id),
        )
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    if session is None:
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Session {resolved_session_id} not found",
        )

    token_device_id = str(token.device_id or "").strip()
    session_device_id = str(getattr(session, "device_id", "") or "").strip()
    if not token_device_id or not session_device_id or token_device_id != session_device_id:
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Authenticated device cannot act as the requested session",
        )
    if normalize_utc_datetime(getattr(session, "closed_at", None)) is not None:
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail="Session is closed",
        )

    return session


def _machine_sessions_list(listing: SessionsListResponse) -> MachineSessionsListResponse:
    """Project a browser session listing onto the machine surface.

    The listing is still built browser-shaped upstream; narrowing it here is
    what keeps control leases and composer copy out of an agent's context
    window. Building it slim in the first place would also save the work, but
    that reaches into the catalog projection and is a separate change.
    """

    return MachineSessionsListResponse(
        sessions=[project_machine_session(session) for session in listing.sessions],
        total=listing.total,
        has_real_sessions=listing.has_real_sessions,
    )


@router.get("/sessions", response_model=MachineSessionsListResponse)
async def list_sessions(
    project: Optional[str] = Query(None, description="Filter by project"),
    provider: Optional[str] = Query(None, description="Filter by provider"),
    environment: Optional[str] = Query(None, description="Filter by environment (production, development, test, e2e)"),
    include_test: bool = Query(False, description="Include test/e2e sessions (default: False)"),
    hide_autonomous: bool = Query(
        True,
        description="Hide autonomous sessions (Task sub-agents and sessions with no user messages)",
    ),
    include_automation: bool = Query(
        False,
        description="Include Hatch automation sessions in otherwise default-hidden lists",
    ),
    device_id: Optional[str] = Query(None, description="Filter by device ID"),
    days_back: Optional[int] = Query(
        None,
        ge=1,
        le=3650,
        description=(
            "Days to look back. Omit with a query to search all indexed history; omit without a query for the default recent window."
        ),
    ),
    query: Optional[str] = Query(
        None,
        description="Content search query. Omit or blank to list recent sessions ordered by last activity.",
    ),
    limit: int = Query(20, ge=1, le=100, description="Max results"),
    offset: int = Query(0, ge=0, description="Offset for pagination"),
    sort: Optional[str] = Query(
        None,
        description="Sort order: relevance|recency|balanced. Default: recency if no query, relevance if query present.",
    ),
    context_mode: str = Query("forensic", description="Context projection mode: forensic|active_context"),
    db: Session | None = Depends(session_detail_db_dependency),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> MachineSessionsListResponse:
    """List sessions with optional filters."""
    # A blank query is an absent query. Searching FTS for "" matches nothing
    # and reads as "empty corpus" rather than "bad call"; the listing path is
    # what a query-less caller actually wants.
    if query is not None and not query.strip():
        query = None
    # An explicit days_back always narrows; an absent one searches all
    # indexed history when a query is present, and keeps the ordinary recent
    # window for a query-less listing.
    days_back = resolve_search_days_back(days_back, has_query=query is not None)
    try:
        params = SessionListParams(
            project=project,
            provider=provider,
            environment=environment,
            include_test=include_test,
            hide_autonomous=hide_autonomous,
            include_automation=include_automation,
            device_id=device_id,
            days_back=days_back,
            query=query,
            limit=limit,
            offset=offset,
            sort=sort,
            context_mode=context_mode,
        )
        # Before the read: the catalog read paths below do not enforce the
        # hook-scope bound themselves, so it has to be applied here or it does
        # not apply in production at all.
        validate_managed_hook_scope(_auth, params)
        owner_id = _resolve_agents_owner_id(db, _auth)
        if query is not None:
            if context_mode != "forensic":
                raise HTTPException(
                    status_code=status.HTTP_422_UNPROCESSABLE_ENTITY,
                    detail={
                        "code": "search_mode_unsupported",
                        "message": "Storage-v2 search does not yet project active-context boundaries.",
                    },
                )
            page = await search_sessions(
                owner_id=int(owner_id),
                query=query,
                project=project,
                provider=provider,
                environment=environment,
                days_back=days_back,
                include_test=include_test,
                include_automation=include_automation,
                hide_autonomous=hide_autonomous,
                device_id=device_id,
                limit=limit + offset,
                timeout_seconds=ARCHIVE_READ_TIMEOUT_SECONDS,
            )
            # Hits are not exhaustive while search-v2 is rebuilding, so report
            # lexical coverage on every search page rather than only on misses.
            coverage_payload = None
            raw_coverage = await read_search_coverage(owner_id=int(owner_id))
            if raw_coverage is not None:
                try:
                    coverage_payload = MachineSearchCoverage.model_validate(raw_coverage)
                except ValidationError:
                    coverage_payload = None
            return MachineSessionsListResponse(
                sessions=[project_machine_session(session) for session in page.sessions[offset : offset + limit]],
                total=len(page.sessions),
                has_real_sessions=bool(page.sessions),
                lanes=[*page.lanes],
                degraded=page.degraded,
                coverage=coverage_payload,
            )
        listing = await asyncio.to_thread(
            list_live_catalog_sessions,
            params=params,
            owner_id=owner_id,
        )
        return _machine_sessions_list(listing)
    except SessionListingError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception("Failed to list sessions")
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail="Failed to list sessions",
        ) from exc


@router.get("/sessions/archive-manifest", response_model=SessionArchiveManifestResponse)
def list_archive_manifest(
    include_test: bool = Query(False, description="Include test/e2e sessions in archive enumeration"),
    hide_autonomous: bool = Query(False, description="Hide autonomous sessions from archive enumeration"),
    include_automation: bool = Query(
        False,
        description="Include Hatch automation sessions in archive enumeration when hiding automation",
    ),
    days_back: int = Query(90, ge=1, le=3650, description="Days to look back"),
    limit: int = Query(100, ge=1, le=200, description="Max results"),
    offset: int = Query(0, ge=0, description="Offset for pagination"),
    db: Session | None = Depends(session_detail_db_dependency),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionArchiveManifestResponse:
    """List sessions for archive sync/backfill without product-surface pagination limits.

    `days_back` applies to recent session activity, not strictly to session start.
    Full-fidelity archival callers should pass `include_test=true` and
    `hide_autonomous=false` explicitly.
    """
    try:
        owner_id = _resolve_agents_owner_id(db, _auth)
        snapshot = canonical_timeline_snapshot(
            {
                "project": None,
                "provider": None,
                "environment": None,
                "include_test": include_test,
                "hide_autonomous": hide_autonomous,
                "include_automation": include_automation,
                "device_id": None,
                "days_back": days_back,
                "limit": limit,
                "offset": offset,
            },
            owner_id=owner_id,
        )
        return build_storage_v2_archive_manifest(snapshot)
    except HTTPException:
        raise
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    except Exception as exc:
        logger.exception("Failed to list archive manifest")
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail="Failed to list archive manifest",
        ) from exc


@router.get("/sessions/startup-context", response_model=StartupContextResponse)
def get_startup_context(
    project: str = Query(..., description="Project name to get startup continuity for"),
    limit: int = Query(
        STARTUP_CONTEXT_DEFAULT_LIMIT,
        ge=1,
        le=STARTUP_CONTEXT_MAX_LIMIT,
        description="Max recent sessions to include",
    ),
    days_back: int = Query(
        STARTUP_CONTEXT_DEFAULT_DAYS_BACK,
        ge=1,
        le=STARTUP_CONTEXT_MAX_DAYS_BACK,
        description="Days to look back for recent project activity",
    ),
    db: Session = Depends(get_db),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> StartupContextResponse:
    """Return a small project-scoped continuity block for session-start hooks."""

    managed_principal = caller_principal(_auth)
    if isinstance(managed_principal, ManagedSessionToken):
        # Absence is not a match: a token with no project must not satisfy the
        # bound, the same way it must not on /agents/sessions.
        token_project = str(managed_principal.project or "").strip()
        if not token_project or token_project != str(project or "").strip():
            raise HTTPException(
                status_code=status.HTTP_403_FORBIDDEN,
                detail="Managed-session hook scope requires a matching project filter",
            )

    try:
        items = load_startup_context_items(
            db,
            project=project,
            limit=limit,
            days_back=days_back,
        )
        return StartupContextResponse(
            project=str(project).strip(),
            session_count=len(items),
            items=[
                StartupContextItemResponse(
                    session_id=item.session_id,
                    thread_root_session_id=item.thread_root_session_id,
                    provider=item.provider,
                    started_at=item.started_at,
                    age=item.age,
                    summary_title=item.summary_title,
                    summary=item.summary,
                )
                for item in items
            ],
            startup_context=render_startup_context(project, items),
        )
    except HTTPException:
        raise
    except Exception as exc:
        logger.exception("Failed to build startup context")
        raise HTTPException(
            status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
            detail="Failed to build startup context",
        ) from exc


@router.get("/sessions/wall", response_model=WallResponse)
async def wall_query(
    repo: Optional[str] = Query(None, description="Filter by git_repo (substring match)"),
    project: Optional[str] = Query(None, description="Filter by project name"),
    days: int = Query(7, ge=1, le=90, description="Days to look back"),
    limit: int = Query(50, ge=1, le=200, description="Max results"),
    include_automation: bool = Query(False, description="Include Hatch automation sessions in wall results"),
    db: Session | None = Depends(no_request_db),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> WallResponse:
    """Wall query: raw signal metadata for sessions on a repo.

    Schema-on-read: returns raw timestamps and facts. The consuming agent
    or UI decides what's relevant — no status bucketing, no pre-computed summaries.
    """
    fetch_limit = min(200, limit * 4 if repo else limit)
    owner_id = _resolve_agents_owner_id(db, _auth)
    snapshot = canonical_timeline_snapshot(
        {
            "project": project,
            "provider": None,
            "environment": None,
            "include_test": False,
            "hide_autonomous": not include_automation,
            "include_automation": include_automation,
            "device_id": None,
            "days_back": days,
            "limit": fetch_limit,
            "offset": 0,
        },
        owner_id=owner_id,
    )
    items = project_storage_v2_wall(
        snapshot,
        repo=repo,
        limit=limit,
    )
    return WallResponse(sessions=items, total=len(items))


_TAIL_ALL_ROLES = frozenset({"user", "assistant", "tool"})
_TAIL_VALID_ROLES = _TAIL_ALL_ROLES | {"system"}
# A tool-heavy transcript can be ~96% tool events, so a narrowed read scans wider.
# The storage-v2 workspace builder has no filter predicate, so any endpoint that
# filters in Python has to over-collect or it returns a page of nothing.
_FILTERED_SCAN_FACTOR = 25
_FILTERED_SCAN_CEILING = 1000
_TAIL_DEFAULT_CONTENT_CHARS = 4000
_TAIL_MAX_CONTENT_CHARS = 100_000


def _parse_tail_content_budget(raw: object) -> int:
    """Resolve the per-event content budget.

    Accepts any non-int as "use the default" for the same reason
    ``_parse_tail_roles`` does: tests_lite calls the endpoint directly, so the
    declared ``Query`` default arrives unresolved.
    """

    if not isinstance(raw, int) or isinstance(raw, bool):
        return _TAIL_DEFAULT_CONTENT_CHARS
    return max(200, min(raw, _TAIL_MAX_CONTENT_CHARS))


def _apply_tail_content_budget(events: list[dict], max_chars: int) -> list[dict]:
    """Cap per-event content and record that it happened.

    A bare slice silently loses the end of the most valuable event — the final
    message — mid-word, and the caller cannot tell it happened or ask for the
    rest. Annotate instead, using the same ``_<field>_truncated`` /
    ``_<field>_full_chars`` convention the MCP layer already applies to
    ``get_session_detail`` events.
    """

    for event in events:
        content = event.get("content")
        if isinstance(content, str) and len(content) > max_chars:
            event["content"] = content[:max_chars]
            event["_content_truncated"] = True
            event["_content_full_chars"] = len(content)
    return events


def _parse_tail_roles(raw: object) -> frozenset[str]:
    """Parse the ``roles`` query parameter into a validated role set.

    Accepts any non-string as "no filter" so the endpoint stays directly
    callable with its declared defaults, which tests_lite does.
    """

    if not isinstance(raw, str) or not raw.strip():
        return _TAIL_ALL_ROLES
    requested = {part.strip().lower() for part in raw.split(",") if part.strip()}
    unknown = requested - _TAIL_VALID_ROLES
    if unknown:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail=f"Unknown roles: {', '.join(sorted(unknown))}. Valid roles: user, assistant, system, tool.",
        )
    if not requested:
        return _TAIL_ALL_ROLES
    return frozenset(requested)


def _tail_response(
    session_id: str,
    events: list[dict],
    roles: frozenset[str],
    *,
    scan_window: int | None,
    window_exhausted: bool,
) -> dict:
    """Build a tail payload that states what was filtered and how far it looked.

    ``scan_window`` is how many events were actually examined to fill a
    role-filtered request. ``None`` means the store filtered by role itself and
    examined the whole session.

    ``window_exhausted`` is the honest answer to "are there more?". Tail cannot
    paginate, so a short result is otherwise ambiguous: True means the scan ran
    out before filling the limit and older matching turns may exist that this
    tool cannot reach.
    """

    return {
        "session_id": session_id,
        "events": events,
        "total": len(events),
        "roles": sorted(roles),
        "scan_window": scan_window,
        "window_exhausted": window_exhausted,
    }


def _live_session_id_via_provider_alias(session_id: UUID, *, owner_id: int) -> UUID | None:
    """Resolve a provider-native id to its Longhouse session id (live catalog).

    Fallback for the live-catalog branches after a primary-key miss, so the id a
    provider hands the user (``claude --resume <uuid>``) resolves too. Returns
    None when the alias is unknown or the catalog is unreachable — the caller
    keeps its original 404 either way.
    """

    try:
        result = resolve_session_alias(str(session_id), owner_id=owner_id)
    except CatalogReadError:
        return None
    resolved = result.get("session_id") if result.get("found") is True else None
    if not resolved:
        return None
    try:
        resolved_id = UUID(str(resolved))
    except ValueError:
        return None
    return resolved_id if resolved_id != session_id else None


@router.get("/sessions/{session_id}/tail")
async def session_tail(
    session_id: UUID,
    limit: int = Query(30, ge=1, le=100, description="Number of recent events to return"),
    roles: str | None = Query(
        None,
        description="Comma-separated roles to include: user, assistant, system, tool. Defaults to user, assistant, and tool.",
    ),
    max_content_chars: int = Query(
        _TAIL_DEFAULT_CONTENT_CHARS,
        ge=200,
        le=_TAIL_MAX_CONTENT_CHARS,
        description=(
            "Per-event content budget. Longer content is cut and annotated with "
            "_content_truncated and _content_full_chars so the caller can re-request it."
        ),
    ),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict:
    """Return the last N events from a session for cross-session reading.

    Tail-biased: fetches the most recent events, then returns them in
    chronological order (oldest first). The reading agent interprets the
    raw log — no summary layer in between.

    ``roles`` filters before the limit applies. Tool output dominates most
    transcripts, so an unfiltered tail of a tool-heavy session can be almost
    entirely noise; ``roles=user,assistant`` returns that many real turns.

    Content over ``max_content_chars`` is cut and annotated rather than dropped
    silently — the last message is usually the point of reading a tail at all.
    """
    requested_roles = _parse_tail_roles(roles)
    content_budget = _parse_tail_content_budget(max_content_chars)
    owner_id = owner_id_from_caller(_auth)
    # The workspace builder has no role predicate, so a narrowed request scans a
    # bounded larger window and trims after filtering. Without this, roles= would
    # return a handful of turns out of `limit` mostly-tool events.
    scan_limit = limit if requested_roles == _TAIL_ALL_ROLES else min(limit * _FILTERED_SCAN_FACTOR, _FILTERED_SCAN_CEILING)
    workspace = await build_storage_v2_workspace(
        session_id=session_id,
        owner_id=int(owner_id),
        branch_mode="head",
        limit=scan_limit,
        anchor="tail",
    )
    if workspace is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    projection = workspace["projection"]
    # Count the raw page before any filtering. Exhaustion has to be keyed off
    # what the store returned, not what survived content and role filters — a
    # full page whose rows mostly lack content would otherwise look like a
    # short scan and wrongly report that nothing older exists.
    scanned = [event for item in projection["items"] if item.get("kind") == "event" and isinstance((event := item.get("event")), dict)]
    events = [
        {
            "id": event["id"],
            "role": event["role"],
            "content": str(event.get("content_text") or event.get("tool_output_text") or ""),
            "tool_name": event.get("tool_name"),
            "timestamp": event["timestamp"],
        }
        for event in scanned
        if event.get("role") in requested_roles and (event.get("content_text") is not None or event.get("tool_output_text") is not None)
    ]
    # Tail-biased: keep the newest events when the scan over-collected. Budget
    # after trimming so dropped events cannot consume it.
    events = _apply_tail_content_budget(events[-limit:], content_budget)
    return _tail_response(
        projection["focus_session_id"],
        events,
        requested_roles,
        scan_window=len(scanned),
        window_exhausted=len(scanned) >= scan_limit,
    )


@router.post("/sessions", response_model=ConsoleSessionCreateResponse, status_code=status.HTTP_201_CREATED)
async def create_console_session(
    body: ConsoleSessionCreate,
    db: Session | None = Depends(no_request_db),
    auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> ConsoleSessionCreateResponse:
    """Create one idle Console thread; no provider process starts here."""

    owner_id = _resolve_agents_owner_id(db, auth)
    provider = body.provider.strip().lower()
    capability = f"{provider}.turn_start"
    registry = get_machine_control_channel_registry()
    if not await capability_ready(registry, owner_id=owner_id, device_id=body.device_id, capability=capability):
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail={"code": "adapter_unavailable", "message": f"Machine Agent does not advertise {capability}"},
        )
    not_ready = provider_not_ready_detail(registry, owner_id=owner_id, device_id=body.device_id, provider=provider)
    if not_ready is not None:
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail=not_ready)
    from zerg.services.live_catalog_launch import resolve_console_effort

    try:
        effort = resolve_console_effort(provider, body.effort)
    except ValueError as exc:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=str(exc)) from exc
    try:
        created = await create_empty_console_session(
            db,
            owner_id=owner_id,
            provider=provider,
            device_id=body.device_id,
            cwd=body.cwd,
            project=body.project,
            display_name=body.display_name,
            provider_config={
                **({"model": body.model.strip()} if body.model and body.model.strip() else {}),
                **({"effort": effort} if effort is not None else {}),
            },
            launch_surface=body.launch_surface,
        )
    except ValueError as exc:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=str(exc)) from exc
    return ConsoleSessionCreateResponse(
        session_id=created.session_id,
        thread_id=created.thread_id,
        created=created.created,
    )


@router.post(
    "/sessions/{session_id}/turns",
    response_model=ConsoleTurnCreateResponse,
    status_code=status.HTTP_202_ACCEPTED,
)
async def create_console_turn(
    session_id: UUID,
    body: ConsoleTurnCreate,
    db: Session | None = Depends(no_request_db),
    auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> ConsoleTurnCreateResponse:
    """Accept one normal Console message and start or queue its turn."""

    owner_id = _resolve_agents_owner_id(db, auth)
    try:
        enqueue_kwargs = {
            "owner_id": owner_id,
            "session_id": session_id,
            "message": body.message,
            "client_request_id": body.client_request_id,
        }
        if "model" in body.model_fields_set:
            enqueue_kwargs["model"] = (body.model or "").strip() or None
        if "effort" in body.model_fields_set:
            enqueue_kwargs["effort"] = (body.effort or "").strip().lower() or None
        turn = await enqueue_catalog_console_turn(**enqueue_kwargs)
    except ConsoleTurnUnavailable as exc:
        http_status = status.HTTP_400_BAD_REQUEST if exc.code == "invalid_effort" else status.HTTP_409_CONFLICT
        raise HTTPException(
            status_code=http_status,
            detail={"code": exc.code, "message": str(exc)},
        ) from exc
    except ConsoleTurnConflict as exc:
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail=str(exc)) from exc
    if turn.error:
        unknown = turn.error_code in {"turn_start_ambiguous", "turn_start_outcome_unknown", "attachment_stage_outcome_unknown"}
        raise HTTPException(
            status_code=INPUT_OUTCOME_UNKNOWN_STATUS if unknown else INPUT_FAILED_STATUS,
            detail={"code": turn.error_code or "provider_launch_failed", "message": turn.error},
        )
    return ConsoleTurnCreateResponse(
        turn_id=turn.turn_id,
        run_id=turn.run_id,
        state=turn.state,
        created=turn.created,
        origin=turn.origin,
    )


@router.patch("/sessions/{session_id}/preferences", response_model=SessionPreferencesResponse)
async def patch_session_preferences(
    session_id: UUID,
    body: SessionPreferencesUpdateRequest,
    db: Session | None = Depends(no_request_db),
    owner_id: int = Depends(_session_preferences_owner_id),
    _single: None = Depends(require_single_tenant),
) -> SessionPreferencesResponse:
    """Update user-owned session preferences (done, read_through, hidden, notification_muted)."""
    if body.done is None and body.read_through is None and body.hidden is None and body.notification_muted is None:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="At least one preference field must be provided",
        )
    if body.done_through is not None and body.done is not True:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="done_through requires done=true",
        )

    read_through = None
    if body.read_through is not None:
        read_through = normalize_utc_datetime(body.read_through)
        if read_through is None:
            raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="read_through must be a valid timestamp")

    done_through = None
    if body.done_through is not None:
        done_through = normalize_utc_datetime(body.done_through)
        if done_through is None:
            raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="done_through must be a valid timestamp")

    from zerg.services.session_preferences import update_session_preferences

    preferences = await update_session_preferences(
        session_id,
        owner_id=owner_id,
        done=body.done,
        done_through=done_through,
        last_read_at=read_through,
        user_hidden_from_timeline=body.hidden,
        notification_muted=body.notification_muted,
    )
    if preferences is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Session not found")
    if preferences.read_through_rejected:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="read_through must not be newer than the latest observed Console result",
        )
    if body.done is not None or body.read_through is not None or body.hidden is not None:
        from zerg.services.session_pubsub import publish_session_read_update

        source = "session_done" if body.done is not None else "timeline_visibility" if body.hidden is not None else "session_read"
        publish_session_read_update(session_id=str(session_id), source=source)
    return SessionPreferencesResponse(
        session_id=str(session_id),
        done_at=preferences.done_at,
        last_read_at=preferences.last_read_at,
        hidden=preferences.user_hidden_from_timeline,
        notification_muted=preferences.notification_muted,
    )


@router.patch("/sessions/{session_id}/config", response_model=SessionConfigResponse)
async def patch_session_config(
    session_id: UUID,
    body: SessionConfigUpdateRequest,
    db: Session | None = Depends(no_request_db),
    owner_id: int = Depends(_session_preferences_owner_id),
    _single: None = Depends(require_single_tenant),
) -> SessionConfigResponse:
    """Persist next-turn model and/or reasoning effort selection on a session."""
    has_model = "model" in body.model_fields_set
    has_effort = "effort" in body.model_fields_set
    if not has_model and not has_effort:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="At least one of model or effort must be provided",
        )

    from zerg.services.session_preferences import update_session_config

    model_clean = body.model.strip() or None if isinstance(body.model, str) else None
    effort_clean = body.effort.strip().lower() or None if isinstance(body.effort, str) else None
    try:
        result = await update_session_config(
            session_id,
            owner_id=owner_id,
            has_model=has_model,
            model=model_clean,
            has_effort=has_effort,
            effort=effort_clean,
        )
    except (CatalogUnavailable, CatalogRemoteError, RuntimeError) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="Live session catalog is temporarily unavailable",
        ) from exc
    if not result.found:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Session not found")
    if result.unavailable == "session_closed":
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail="Session is closed")
    if result.unavailable == "not_console_session":
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail="Session does not accept Console config overrides",
        )
    if result.unavailable == "execution_target_missing":
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail="Session execution target is missing",
        )
    if result.invalid_effort:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=result.invalid_effort)

    from zerg.services.session_pubsub import publish_session_runtime_update

    publish_session_runtime_update(
        session_id=str(session_id),
        provider=None,
        source="session_config",
        catalog_commit_seq=result.commit_seq,
    )
    return SessionConfigResponse(
        session_id=str(session_id),
        selected_model=result.selected_model,
        selected_effort=result.selected_effort,
    )


@router.get("/sessions/{session_id}", response_model=MachineSessionResponse)
def get_session(
    session_id: UUID,
    response: Response,
    db: Session | None = Depends(session_detail_db_dependency),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
    owner_id: int | None = Depends(_no_viewer_owner_id),
) -> MachineSessionResponse:
    """Get a single session by ID, projected for the machine surface."""
    return project_machine_session(
        session_detail_payload(
            session_id=session_id,
            response=response,
            db=db,
            _auth=_auth,
            owner_id=owner_id,
        )
    )


class SessionChildReferenceResponse(UTCBaseModel):
    """One source-authored child relationship, resolved or historical."""

    session_id: str | None = None
    provider_session_id: str
    parent_tool_call_id: str | None = None
    metadata: dict[str, object] = Field(default_factory=dict)
    kind: str
    source_epoch: str
    source_position: int
    at: str


class SessionSubagentResponse(UTCBaseModel):
    """One worker or fork transcript a session's tool call spawned."""

    session_id: str
    provider: str
    provider_session_id: str | None = None
    parent_session_id: str | None = None
    parent_tool_call_id: str | None = None
    parent_agent_id: str | None = None
    run_id: str | None = None
    agent_type: str | None = None
    description: str | None = None
    model: str | None = None
    is_fork: bool | None = None
    spawn_depth: int | None = None
    finished: bool | None = None
    live_status: str | None = None
    duration_ms: int | None = None
    input_tokens: int | None = None
    output_tokens: int | None = None
    total_tokens: int | None = None
    context_tokens: int | None = None
    context_window: int | None = None
    started_at: str | None = None
    last_activity_at: str | None = None
    ended_at: str | None = None
    user_messages: int = 0
    assistant_messages: int = 0
    tool_calls: int = 0
    title: str | None = None
    first_user_message_preview: str | None = None
    last_visible_text_preview: str | None = None
    metadata: dict[str, object] = Field(default_factory=dict)


class SessionSubagentsResponse(UTCBaseModel):
    """Children and bounded source references of one session."""

    session_id: str
    children: list[SessionSubagentResponse]
    child_references: list[SessionChildReferenceResponse] = Field(default_factory=list)


@router.get("/sessions/{session_id}/subagents", response_model=SessionSubagentsResponse)
async def list_session_subagents(
    session_id: UUID,
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
    owner_id: int | None = Depends(_no_viewer_owner_id),
) -> SessionSubagentsResponse:
    """List the worker transcripts this session spawned.

    These rows are hidden from the timeline on purpose — a subagent is a turn
    artifact, not a session someone started. This is the route that makes them
    reachable from the work they belong to.
    """

    if owner_id is None:
        # `_no_viewer_owner_id` is a viewer-scope guard, not a resolver: it
        # always returns None for a machine token. The single-tenant owner is
        # the same one the catalog read gateway uses everywhere else.
        from zerg.services.catalog_read_gateway import active_owner_id

        owner_id = active_owner_id()
    if owner_id is None:
        raise HTTPException(status_code=400, detail="owner-scoped request required")
    catalog = get_catalogd_client()
    if catalog is None:
        raise HTTPException(status_code=503, detail={"code": "catalog_unavailable", "message": "The live catalog is unavailable."})
    try:
        result = await catalog.call(
            "session.subagents.list.v2",
            {"session_id": str(session_id), "owner_id": str(owner_id)},
            # Match timeline.py's subagents read timeout so long-running
            # sessions do not 503 at the 1 s default when a workspace read
            # holds a catalogd read slot.
            timeout_seconds=4.25,
        )
    except (CatalogRemoteError, CatalogUnavailable) as exc:
        raise HTTPException(
            status_code=503,
            detail={"code": "catalog_unavailable", "message": "The live catalog is unavailable."},
        ) from exc
    if result.get("found") is not True:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Session not found")
    return SessionSubagentsResponse(
        session_id=str(session_id),
        children=[SessionSubagentResponse(**child) for child in result.get("children") or []],
        child_references=[SessionChildReferenceResponse(**reference) for reference in result.get("child_references") or []],
    )


@router.post("/sessions/{session_id}/resume-intent", response_model=SessionResumeIntentResponse)
def create_session_resume_intent(
    session_id: UUID,
    response: Response,
    db: Session | None = Depends(session_detail_db_dependency),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
    owner_id: int | None = Depends(_no_viewer_owner_id),
) -> SessionResumeIntentResponse:
    """Return an exact local terminal handoff when cold Helm Resume is proven."""
    session = session_detail_payload(
        session_id=session_id,
        response=response,
        db=db,
        _auth=_auth,
        owner_id=owner_id,
    )
    return build_session_resume_intent(session)


def session_detail_payload(
    *,
    session_id: UUID,
    response: Response,
    db: Session | None,
    _auth: object,
    owner_id: int | None,
) -> SessionResponse:
    """Build the full session detail.

    The browser's timeline detail route delegates here, so this stays the
    browser shape; only the machine route narrows it. Collapsing the two would
    hand web and iOS an archival projection with no control state.
    """
    effective_owner_id = owner_id
    if effective_owner_id is None:
        effective_owner_id = owner_id_from_caller(_auth)

    def _read_live(sid: UUID):
        try:
            return read_live_catalog_session(sid, owner_id=effective_owner_id)
        except CatalogReadError as exc:
            response_status = {
                "canonical_owner_required": status.HTTP_401_UNAUTHORIZED,
                "shadow_fact_head_limit_exceeded": status.HTTP_409_CONFLICT,
            }.get(exc.code, status.HTTP_503_SERVICE_UNAVAILABLE)
            if response_status == status.HTTP_503_SERVICE_UNAVAILABLE:
                raise catalog_read_unavailable(exc) from exc
            raise HTTPException(
                status_code=response_status,
                detail={"code": exc.code, "message": exc.message},
            ) from exc

    result, provider_session_id, commit_seq = _read_live(session_id)
    if result is None:
        resolved = _live_session_id_via_provider_alias(session_id, owner_id=int(effective_owner_id))
        if resolved is not None:
            session_id = resolved
            result, provider_session_id, commit_seq = _read_live(session_id)
    if result is None:
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Session {session_id} not found",
        )
    response.headers["X-Catalog-Commit-Seq"] = commit_seq
    response.headers["X-Session-State-Serve"] = "canonical_session_detail"
    if provider_session_id:
        response.headers["X-Provider-Session-ID"] = provider_session_id
    return _with_provider_sign_in_notice(result, owner_id=int(effective_owner_id))


def _with_provider_sign_in_notice(result: SessionResponse, *, owner_id: int) -> SessionResponse:
    """Attach the machine's own report that this session's provider is signed out there.

    Read live from the control channel, not the catalog: readiness is machine
    state, not session history. A copy, so a cached catalog result is never changed.
    """
    if not result.device_id:
        return result
    registry = get_machine_control_channel_registry()
    info = registry.info(owner_id=owner_id, device_id=result.device_id)
    if info is None:
        return result
    notice = provider_sign_in_notice(
        info.provider_readiness.get(result.provider),
        provider=result.provider,
        machine_name=info.machine_name or result.device_id,
    )
    return result.model_copy(update={"provider_sign_in_notice": notice}) if notice else result


@router.get("/sessions/{session_id}/thread", response_model=SessionThreadResponse)
async def get_session_thread(
    session_id: UUID,
    response: Response,
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
    owner_id: int | None = Depends(_no_viewer_owner_id),
) -> SessionThreadResponse:
    """Get all concrete continuations in a logical thread."""
    effective_owner_id = owner_id if owner_id is not None else owner_id_from_caller(_auth)
    workspace = await build_storage_v2_workspace(
        session_id=session_id,
        owner_id=int(effective_owner_id),
        branch_mode="head",
        limit=1,
    )
    if workspace is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    return workspace["thread"]


@router.get("/sessions/{session_id}/events", response_model=EventsListResponse)
async def get_session_events(
    session_id: UUID,
    thread_id: Optional[UUID] = Query(
        None,
        description="Thread lane to inspect; defaults to the primary session thread",
    ),
    roles: Optional[str] = Query(None, description="Comma-separated roles to filter"),
    tool_name: Optional[str] = Query(None, description="Exact tool name filter, e.g. Bash"),
    query: Optional[str] = Query(None, description="Content search within session events"),
    context_mode: str = Query("forensic", description="Context projection mode: forensic|active_context"),
    branch_mode: str = Query("head", description="Branch projection mode: head|all"),
    anchor: str = Query("start", description="Page anchor: start|tail"),
    limit: int = Query(100, ge=1, le=1000, description="Max results"),
    offset: int = Query(0, ge=0, description="Offset for pagination"),
    cursor: Optional[str] = Query(None, description="Exclusive storage-v2 cursor for the next page"),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> EventsListResponse:
    """Get events for a session."""
    if offset:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="Storage-v2 event pagination uses cursor instead of offset",
        )
    owner_id = owner_id_from_caller(_auth)
    role_filter = {value.strip() for value in roles.split(",") if value.strip()} if roles else None
    # The workspace builder has no filter predicate, so filtering a page-sized
    # window drops matches that were never fetched. `max_events=3,
    # roles=assistant` on a transcript that opens with user and system events
    # returned zero events beside a total of 1286. Over-collect, filter, then
    # trim — same shape as the tail endpoint.
    filtered = role_filter is not None or tool_name is not None or query is not None
    scan_limit = min(limit * _FILTERED_SCAN_FACTOR, _FILTERED_SCAN_CEILING) if filtered else limit
    projection = await build_storage_v2_projection(
        session_id=session_id,
        owner_id=int(owner_id),
        branch_mode=branch_mode,
        limit=scan_limit,
        cursor=cursor,
        anchor=anchor,
    )
    if projection is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    all_events = [item["event"] for item in projection["items"] if item.get("kind") == "event" and item.get("event")]
    events = list(all_events)
    if tool_name is not None:
        events = [event for event in events if event.get("tool_name") == tool_name]
    if query is not None:
        needle = query.casefold()

        def _matches_query(event: dict) -> bool:
            for text_field in ("content_text", "tool_output_text"):
                if needle in str(event.get(text_field) or "").casefold():
                    return True
            tool_inp = event.get("tool_input_json")
            if tool_inp is not None:
                try:
                    serialized_inp = json.dumps(tool_inp, ensure_ascii=False)
                except (TypeError, ValueError):
                    serialized_inp = str(tool_inp)
                if needle in serialized_inp.casefold():
                    return True
            return False

        matched_events = [event for event in events if _matches_query(event)]
        matched_call_ids = {str(event["tool_call_id"]) for event in matched_events if event.get("tool_call_id")}
        if matched_call_ids and role_filter is None:
            matched_ids = {id(event) for event in matched_events}
            events = [
                event
                for event in events
                if id(event) in matched_ids or (event.get("tool_call_id") and str(event["tool_call_id"]) in matched_call_ids)
            ]
        else:
            events = matched_events
    if role_filter is not None:
        events = [event for event in events if event.get("role") in role_filter]
    next_cursor = projection.get("next_cursor")
    has_more = projection.get("has_more") is True
    if filtered and len(events) > limit:
        # Keep the end of the window when the caller anchored at the tail, the
        # start otherwise. Resume from the last event actually returned so the
        # next page cannot skip matches that this trim discarded.
        events = events[-limit:] if anchor == "tail" else events[:limit]
        has_more = True
        if anchor != "tail":
            next_cursor = events[-1].get("cursor") or next_cursor
    return EventsListResponse(
        events=events,
        total=int(projection["total"]),
        branch_mode=branch_mode,
        abandoned_events=int(projection["abandoned_events"]),
        generation_id=projection.get("generation_id"),
        next_cursor=next_cursor,
        has_more=has_more,
    )


@router.get("/sessions/{session_id}/projection", response_model=SessionProjectionResponse)
async def get_session_projection(
    session_id: UUID,
    response: Response,
    thread_id: Optional[UUID] = Query(
        None,
        description="Thread lane to project; defaults to the primary session thread",
    ),
    branch_mode: str = Query("head", description="Branch projection mode: head|all"),
    anchor: str = Query("start", description="Page anchor: start|tail"),
    limit: int = Query(100, ge=1, le=1000, description="Max projected items"),
    offset: int = Query(0, ge=0, description="Offset within the stitched projection"),
    cursor: Optional[str] = Query(None, description="Exclusive storage-v2 cursor for the next page"),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionProjectionResponse:
    """Get the stitched lineage-path projection for a focused session."""
    if offset:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="Storage-v2 projection pagination uses cursor instead of offset",
        )
    owner_id = owner_id_from_caller(_auth)
    projection = await build_storage_v2_projection(
        session_id=session_id,
        owner_id=int(owner_id),
        branch_mode=branch_mode,
        limit=limit,
        cursor=cursor,
        anchor=anchor,
    )
    if projection is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    return projection


@router.get("/sessions/{session_id}/workspace")
async def get_session_workspace(
    session_id: UUID,
    response: Response,
    branch_mode: str = Query("head", description="Branch projection mode: head|all"),
    limit: int = Query(100, ge=1, le=1000, description="Max projected items"),
    cursor: Optional[str] = Query(None, description="Exclusive storage-v2 cursor for the next older page"),
    detail: str = Query(
        "full",
        description="full sends every tool body; lite sends each as its collapsed preview (fetch full bodies from /event-bodies)",
    ),
    _auth: DeviceToken | ManagedSessionToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionWorkspaceResponse | dict[str, object]:
    """Get the focused session, its thread, and the first projection page in one round trip."""
    timing = ServerTimingRecorder(surface="session_detail")
    response.headers["Cache-Control"] = "no-store"
    owner_value = owner_id_from_caller(_auth)
    storage_workspace = await build_storage_v2_workspace(
        session_id=session_id,
        owner_id=int(owner_value),
        branch_mode=branch_mode,
        limit=limit,
        cursor=cursor,
        timing=timing,
        detail=detail,
    )
    if storage_workspace is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail=f"Session {session_id} not found")
    timing.apply(response)
    return storage_workspace


@router.get("/sessions/{session_id}/turn-index", response_model=SessionTurnIndexResponse)
async def get_agents_session_turn_index(
    session_id: UUID,
    branch_mode: str = Query("head", description="Branch projection mode: head|all"),
    limit: int = Query(500, ge=1, le=5000, description="Newest turns to return"),
    _auth: DeviceToken | ManagedSessionToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
):
    """The newest `limit` user turns of the session, oldest first, from the catalog's turn index."""
    return await read_session_turn_index(
        session_id=session_id, owner_id=int(owner_id_from_caller(_auth)), branch_mode=branch_mode, limit=limit
    )


@router.get("/sessions/{session_id}/event-bodies", response_model=SessionEventBodiesResponse)
async def get_session_event_bodies(
    session_id: UUID,
    cursor: list[str] = Query(..., description="Transcript cursors of the events to return in full (repeatable, at most 20)"),
    _auth: DeviceToken | ManagedSessionToken | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionEventBodiesResponse | dict[str, object]:
    """Full tool bodies for rows a lite transcript page sent as previews."""
    return await read_storage_v2_event_bodies(
        session_id=session_id,
        owner_id=int(owner_id_from_caller(_auth)),
        cursors=cursor,
    )


@router.get("/sessions/{session_id}/export")
async def export_session(
    session_id: UUID,
    branch_mode: str = Query("head", description="Branch projection mode for export: head|all"),
    db: Session | None = Depends(session_detail_db_dependency),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> Response:
    """Export session as JSONL for Claude Code --resume."""
    owner_id = owner_id_from_caller(_auth)
    try:
        return await build_storage_v2_raw_export(
            session_id=session_id,
            owner_id=int(owner_id),
            branch_mode=branch_mode,
        )
    except HTTPException as exc:
        if exc.status_code != status.HTTP_404_NOT_FOUND:
            raise
        resolved = await asyncio.to_thread(_live_session_id_via_provider_alias, session_id, owner_id=int(owner_id))
        if resolved is None:
            raise
        return await build_storage_v2_raw_export(
            session_id=resolved,
            owner_id=int(owner_id),
            branch_mode=branch_mode,
        )


def _is_hex_digest(value: str) -> bool:
    return len(value) == 64 and all(character in "0123456789abcdef" for character in value)


def _project_archive_object(item: dict[str, object]) -> dict[str, object]:
    return {
        "envelope_id": str(item["envelope_id"]),
        "object_hash": str(item["object_hash"]),
        "machine_id": str(item["machine_id"]),
        "provider": str(item["provider"]),
        "opaque_source_id": str(item["opaque_source_id"]),
        "source_epoch": str(item["source_epoch"]),
        "range_kind": str(item["range_kind"]),
        "range_start": str(item["range_start"]),
        "range_end": str(item["range_end"]),
        "record_count": int(item["record_count"]),
        "uncompressed_size": int(item["uncompressed_size"]),
        "compressed_size": int(item["compressed_size"]),
        "provenance_kind": str(item["provenance_kind"]),
        "commit_seq": str(item["commit_seq"]),
    }


@router.get("/sessions/{session_id}/objects/manifest")
async def read_session_object_manifest(
    session_id: UUID,
    limit: int = Query(256, ge=1, le=512, description="Objects per page"),
    cursor: Optional[str] = Query(None, description="Exclusive cursor from a previous page's next_cursor"),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    """List the immutable raw objects that make up one session's transcript.

    This is the replication inventory: metadata only, paged, and bounded by the
    page limit rather than by session size. Bytes move through the per-object
    fetch route, never through here. ``deleted`` is surfaced instead of being
    turned into a 404 so a replica can tell "this session is gone" from "this
    session was never here", which is what lets deletion propagate.

    The cursor is source-ordered, so it is only a resume point inside one
    inventory. A new source epoch can insert rows *before* a saved cursor; a
    consumer that must not miss appends re-lists the session when the transcript
    revision changes and diffs against what it already holds.
    """

    owner_id = int(owner_id_from_caller(_auth))
    after_source_key: str | None = None
    if cursor is not None:
        try:
            after = decode_raw_export_cursor_token(cursor)
        except ValueError as exc:
            raise HTTPException(status_code=status.HTTP_422_UNPROCESSABLE_ENTITY, detail=str(exc)) from exc
        if after.session_id != session_id:
            raise HTTPException(
                status_code=status.HTTP_422_UNPROCESSABLE_ENTITY,
                detail="Cursor belongs to a different session",
            )
        after_source_key = json.dumps(
            [
                after.machine_id,
                after.provider,
                after.opaque_source_id,
                str(after.source_epoch),
                f"{after.range_start:020d}",
                after.envelope_id,
            ],
            separators=(",", ":"),
        )
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="The session catalog is temporarily unavailable",
        )
    try:
        manifest = await catalogd.call(
            "storage.session.raw_manifest.v2",
            {
                "session_id": str(session_id),
                "owner_id": str(owner_id),
                "after_source_key": after_source_key,
                "limit": limit,
            },
        )
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="The session catalog is temporarily unavailable",
        ) from exc
    raw_objects = manifest.get("objects")
    if not isinstance(raw_objects, list):
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="The catalog returned an invalid raw manifest",
        )
    objects = [item for item in raw_objects if isinstance(item, dict)]
    has_more = manifest.get("objects_truncated") is True
    session = manifest.get("session") if isinstance(manifest.get("session"), dict) else {}
    next_cursor = None
    if has_more and objects:
        last = objects[-1]
        next_cursor = raw_export_cursor_token(
            RawExportCursor(
                session_id=session_id,
                machine_id=str(last["machine_id"]),
                provider=str(last["provider"]),
                opaque_source_id=str(last["opaque_source_id"]),
                source_epoch=UUID(str(last["source_epoch"])),
                range_start=int(str(last["range_start"])),
                envelope_id=str(last["envelope_id"]),
            )
        )
    return {
        "v": 1,
        "session_id": str(session_id),
        "found": manifest.get("found") is True,
        "deleted": manifest.get("deleted") is True,
        "deletion_revision": manifest.get("deletion_revision"),
        "transcript_revision": session.get("transcript_revision"),
        "objects": [_project_archive_object(item) for item in objects],
        "next_cursor": next_cursor,
        "has_more": has_more,
    }


@router.get("/sessions/{session_id}/objects/{envelope_id}")
async def fetch_session_object(
    session_id: UUID,
    envelope_id: str,
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> Response:
    """Serve one immutable raw object exactly as it is stored.

    The body is the stored zstd bytes of a single content-addressed object,
    bounded by the storage layer's own 40 MiB cap. The bytes are hash-verified
    in a background worker lane before any header is sent, so corruption is a
    503 rather than a truncated body. Replication reads on that lane on purpose:
    the user-read lane is one worker wide, and a replica sweep must never turn an
    ordinary session read into a 503.
    """

    if not _is_hex_digest(envelope_id):
        raise HTTPException(
            status_code=status.HTTP_422_UNPROCESSABLE_ENTITY,
            detail="envelope_id must be a lowercase SHA-256 digest",
        )
    owner_id = int(owner_id_from_caller(_auth))
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="The session catalog is temporarily unavailable",
        )
    try:
        neighborhood = await catalogd.call(
            "storage.session.raw_neighborhood.v2",
            {"session_id": str(session_id), "owner_id": str(owner_id), "envelope_id": envelope_id},
        )
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="The session catalog is temporarily unavailable",
        ) from exc
    if neighborhood.get("found") is not True:
        # The tombstone lookup behind this is not owner-scoped, so a distinct
        # "deleted" response would let any authenticated caller tell a real
        # deleted session from one they may not see. Object fetch answers 404
        # uniformly, matching the deletion API's indistinguishable-not-found
        # behaviour; replication learns about deletion from the manifest.
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Session {session_id} not found",
        )
    rows = neighborhood.get("objects")
    item = (
        next((row for row in rows if isinstance(row, dict) and row.get("envelope_id") == envelope_id), None)
        if isinstance(rows, list)
        else None
    )
    if item is None:
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Object {envelope_id} is not part of session {session_id}",
        )
    workers = get_raw_object_worker_pool()
    try:
        data = await workers.read_verified_compressed(
            str(item["object_path"]),
            str(item["object_hash"]),
            str(item["tenant_id"]),
        )
    except (KeyError, RawObjectCorruptError, RawObjectWorkerError) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="The immutable raw object could not be verified",
        ) from exc
    return Response(
        content=data,
        media_type="application/zstd",
        headers={
            "Cache-Control": "public, max-age=31536000, immutable",
            "X-Content-Type-Options": "nosniff",
        },
    )


@router.get("/sessions/{session_id}/archive-bundle", response_model=SessionArchiveBundleResponse)
async def export_session_archive_bundle(
    session_id: UUID,
    branch_mode: str = Query("head", description="Archive bundle branch projection mode. v1 supports head only."),
    db: Session | None = Depends(session_detail_db_dependency),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> SessionArchiveBundleResponse:
    """Export a versioned archive bundle for the current session head."""
    if branch_mode != "head":
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="branch_mode must be 'head' for archive bundle export",
        )

    try:
        owner_id = owner_id_from_caller(_auth)
        result = await build_storage_v2_archive_bundle(
            session_id=session_id,
            owner_id=int(owner_id),
            branch_mode=branch_mode,
        )
    except (ArchiveTranscriptUnavailable, RawObjectWorkerError, RawObjectCorruptError) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=f"Transcript raw bytes unavailable for session {session_id}: {exc}",
        ) from exc
    except (CatalogRemoteError, CatalogUnavailable, RuntimeError) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail=f"Archive catalog unavailable for session {session_id}: {exc}",
        ) from exc
    if result is None:
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail=f"Session {session_id} not found",
        )

    return result


class DirectedInputCreate(UTCBaseModel):
    """Create provider-neutral input for another managed session."""

    target_session_id: UUID
    text: str = Field(max_length=_DIRECTED_INPUT_MAX_CHARS)
    client_request_id: str = Field(..., min_length=1, max_length=255)


class DirectedInputReply(UTCBaseModel):
    """Reply to one inbound directed input."""

    text: str = Field(max_length=_DIRECTED_INPUT_MAX_CHARS)
    client_request_id: str = Field(..., min_length=1, max_length=255)


class ManagedLocalLaunchOutcomeRequest(UTCBaseModel):
    """Provider-observed result for a registered Helm launch transaction."""

    run_id: UUID
    outcome: Literal["confirmed", "aborted"]
    error_code: str | None = Field(None, min_length=1, max_length=64)
    error_message: str | None = Field(None, min_length=1, max_length=2000)


@router.post("/sessions/{session_id}/launch-outcome")
async def record_managed_local_launch_outcome(
    session_id: UUID,
    body: ManagedLocalLaunchOutcomeRequest,
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, str | bool | None]:
    """Confirm provider readiness or abort a registered launch, exactly once."""

    if isinstance(caller_principal(_auth), ManagedSessionToken):
        raise HTTPException(status_code=status.HTTP_403_FORBIDDEN, detail="A device token is required")
    device_id = str(getattr(_auth, "device_id", "") or "").strip()
    if not device_id:
        raise HTTPException(status_code=status.HTTP_403_FORBIDDEN, detail="Device token is missing device identity")
    owner_id = owner_id_from_caller(_auth)
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="Launch outcomes require catalogd",
            headers=catalog_backpressure_headers(),
        )
    error_code = body.error_code
    error_message = body.error_message
    if body.outcome == "confirmed":
        error_code = None
        error_message = None
    elif error_code is None:
        error_code = "provider_launch_failed"
    outcome = {
        "session_id": str(session_id),
        "run_id": str(body.run_id),
        "owner_id": owner_id,
        "device_id": device_id,
        "state": "adopted" if body.outcome == "confirmed" else "failed",
        "error_code": error_code,
        "error_message": error_message,
        "observed_at": datetime.now(timezone.utc).isoformat(),
    }
    try:
        from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS

        result = await catalogd.call(
            "session.launch.local.finish.v2",
            {"outcome": outcome},
            timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
        )
    except CatalogRemoteError as exc:
        if exc.code == "not_found":
            raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Launch was not found") from exc
        if exc.code == "conflict":
            raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail=str(exc)) from exc
        raise HTTPException(status_code=status.HTTP_500_INTERNAL_SERVER_ERROR, detail="Launch outcome was rejected") from exc
    except CatalogUnavailable as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="Launch outcomes require catalogd",
            headers=catalog_backpressure_headers(),
        ) from exc
    launch = result.get("launch") or {}
    return {
        "recorded": True,
        "session_id": str(session_id),
        "run_id": str(body.run_id),
        "launch_state": str(launch.get("launch_state") or ""),
        "error_code": launch.get("launch_error_code"),
    }


@router.post("/sessions/{session_id}/coordination-token")
async def issue_session_coordination_token(
    session_id: UUID,
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, str]:
    """Issue fresh adapter-only authority when a managed session is resumed."""

    if isinstance(caller_principal(_auth), ManagedSessionToken):
        raise HTTPException(status_code=status.HTTP_403_FORBIDDEN, detail="A device token is required")
    from zerg.auth.managed_session_tokens import MANAGED_SESSION_SCOPE_COORDINATION
    from zerg.auth.managed_session_tokens import issue_managed_session_token
    from zerg.services.live_control_catalog import load_live_control_session_snapshot

    owner_id = owner_id_from_caller(_auth)
    try:
        session = load_live_control_session_snapshot(session_id, owner_id=owner_id)
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    if session is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Session not found")
    if not provider_supports_coordination_tools(getattr(session, "provider", None)):
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail="Session provider has no coordination tools")
    token_device_id = str(getattr(_auth, "device_id", "") or "").strip()
    session_device_id = str(getattr(session, "device_id", "") or "").strip()
    if not token_device_id or not session_device_id or token_device_id != session_device_id:
        raise HTTPException(status_code=status.HTTP_403_FORBIDDEN, detail="Session belongs to another device")
    # Device match alone is not provenance. Without these, a device token could
    # mint session-scoped coordination authority for any same-device session of
    # a supported provider -- including a Shadow session Longhouse never
    # launched, or one that ended weeks ago. This endpoint exists for one
    # narrow case: a managed session being resumed.
    if normalize_utc_datetime(getattr(session, "closed_at", None)) is not None:
        raise HTTPException(status_code=status.HTTP_409_CONFLICT, detail="Session is closed")
    if not _session_is_managed_for_coordination(session):
        raise HTTPException(
            status_code=status.HTTP_409_CONFLICT,
            detail="Coordination authority is only issued for managed sessions",
        )
    token = issue_managed_session_token(
        owner_id=owner_id,
        session_id=str(session_id),
        project=getattr(session, "project", None),
        device_id=session_device_id,
        scope=MANAGED_SESSION_SCOPE_COORDINATION,
    )
    return {"coordination_token": token}


def _session_is_managed_for_coordination(session: object) -> bool:
    """Whether Longhouse ever owned this session's control path.

    Shadow sessions are discovered, not launched, so they never acquire a
    SessionConnection. The catalog snapshot projects those rows into
    ``catalog_facts["connections"]``; an empty list is the durable marker that
    this session is unmanaged, which is exactly who must not receive
    session-scoped coordination authority.
    """

    facts = getattr(session, "catalog_facts", None)
    if not isinstance(facts, dict):
        return False
    connections = facts.get("connections")
    return isinstance(connections, list) and bool(connections)


_DIRECTED_INPUT_MUTATIONS = frozenset({"directed_input.create.v2", "directed_input.link_receipt.v2"})


async def _directed_input_call(method: str, params: dict[str, Any]) -> dict[str, Any]:
    from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS

    catalogd = get_catalogd_client()
    if catalogd is None:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="Directed input is unavailable")
    # Reads keep the hot budget. Delivering a message between agents is a
    # user-initiated mutation, and the one-second read bound turned ordinary
    # write latency into a delivery the sender was told had failed. Derived
    # from the method rather than passed in, so a new call site cannot forget.
    timeout_seconds = MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS if method in _DIRECTED_INPUT_MUTATIONS else 1.0
    try:
        return await catalogd.call(method, params, timeout_seconds=timeout_seconds)
    except CatalogRemoteError as exc:
        status_code = {
            "not_found": status.HTTP_404_NOT_FOUND,
            "forbidden": status.HTTP_403_FORBIDDEN,
            "conflict": status.HTTP_409_CONFLICT,
        }.get(exc.code, status.HTTP_503_SERVICE_UNAVAILABLE)
        raise HTTPException(status_code=status_code, detail=str(exc)) from exc
    except CatalogUnavailable as exc:
        if exc.outcome_unknown:
            # The write may have committed with only its answer lost. Reporting
            # "unavailable" invites a resend, and a resend arrives under a new
            # client_request_id, so the catalog's own dedupe cannot match it and
            # the peer receives the message twice. Say what is actually known.
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={
                    "code": "directed_input_outcome_unknown",
                    "message": (
                        "Directed input may already have been delivered; the catalog did not answer in time. "
                        "Check the target session's inbox before sending again."
                    ),
                },
            ) from exc
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="Directed input is unavailable") from exc


async def _attempt_directed_input_delivery(
    *,
    owner_id: int,
    sender_session,
    target_session,
    directed_input: dict[str, Any],
) -> dict[str, Any]:
    from zerg.services.live_control_catalog import live_control_session_capability_available

    if not provider_supports_live_directed_input(getattr(target_session, "provider", None)):
        return directed_input
    if not live_control_session_capability_available(target_session, capability="send"):
        return directed_input

    input_request_id = f"directed-input-{directed_input['id']}"
    injected_text = render_directed_input_envelope(
        source_session=sender_session,
        input_id=int(directed_input["id"]),
        text=str(directed_input["text"]),
    )
    from zerg.routers.session_chat import INPUT_INTENT_FOLLOW_UP
    from zerg.routers.session_chat import INPUT_INTENT_STEER
    from zerg.routers.session_chat import SessionInputRequest
    from zerg.routers.session_chat import _create_catalog_session_input_response
    from zerg.routers.session_chat import _provider_supports_steer
    from zerg.services.live_control_catalog import live_control_session_activity_state
    from zerg.services.session_state_contract import STEERABLE_ACTIVITY_STATES

    async def _deliver(intent: str, client_request_id: str):
        return await _create_catalog_session_input_response(
            source_session=target_session,
            owner_id=owner_id,
            body=SessionInputRequest(text=injected_text, intent=intent, client_request_id=client_request_id),
            db=None,
        )

    # A coworker reads a message between tasks, not after the whole project:
    # a target with a running turn gets the message after its current tool
    # call (a steer), as attributed peer input it may use or ignore. OMP turns
    # run for hours, so waiting for the turn boundary let most peer messages
    # expire undelivered (83 expired vs 35 delivered on david010, 14 days to
    # 2026-10-09). A target at a turn boundary gets an ordinary durable turn start.
    response = None
    steer_request_id = f"{input_request_id}-steer"
    try:
        activity_state = await live_control_session_activity_state(target_session.id, owner_id=owner_id)
    except Exception:
        logger.debug("Directed input %s could not read target activity", directed_input.get("id"), exc_info=True)
        activity_state = None
    if activity_state in STEERABLE_ACTIVITY_STATES and _provider_supports_steer(target_session):
        try:
            response = await _deliver(INPUT_INTENT_STEER, steer_request_id)
        except HTTPException as exc:
            detail = exc.detail if isinstance(exc.detail, dict) else {}
            definite_refusal = exc.status_code == status.HTTP_409_CONFLICT and (
                detail.get("delivery_status") == "failed"
                or detail.get("code") == "steer_requires_active_turn"
                or detail.get("error_code") == "steer_requires_active_turn"
                or detail.get("disposition") == "rejected"
            )
            if not definite_refusal:
                # The steer may have reached the model; sending it again could
                # duplicate it. The message stays readable in the target's inbox.
                logger.info("Directed input %s steer outcome unknown: %s", directed_input.get("id"), exc.detail)
                receipt = await _directed_input_receipt_for(owner_id, target_session, steer_request_id)
                return await _link_directed_input_receipt(owner_id, directed_input, receipt)
            # The turn ended between the observation and the steer: deliver it
            # as an ordinary turn start instead of dropping it.
            response = None
        except Exception:
            # Not a definite refusal: the steer may have reached the model, so
            # it is not resent; the message stays readable in the inbox.
            logger.warning("Directed input %s steer outcome unknown", directed_input.get("id"), exc_info=True)
            receipt = await _directed_input_receipt_for(owner_id, target_session, steer_request_id)
            return await _link_directed_input_receipt(owner_id, directed_input, receipt)
        if response is not None:
            return await _link_directed_input_receipt(owner_id, directed_input, response.live_input_id)

    try:
        # Directed input is always durable. It used to pick `auto` when the
        # target looked idle, which dispatched live and failed terminally if the
        # control channel happened to be down — so a message to an idle peer was
        # dropped while the same message to a busy peer was queued safely. The
        # target's phase is a fact about timing, never about whether the message
        # survives; the sender chose to send, and that choice owns the
        # semantics.
        response = await _deliver(INPUT_INTENT_FOLLOW_UP, input_request_id)
    except HTTPException as exc:
        logger.info("Directed input %s was persisted without live delivery: %s", directed_input.get("id"), exc.detail)
        response = None
    except Exception:
        logger.warning("Directed input %s live delivery failed", directed_input.get("id"), exc_info=True)
        response = None

    receipt_id = response.live_input_id if response is not None else None
    if receipt_id is None:
        receipt_id = await _directed_input_receipt_for(owner_id, target_session, input_request_id)
    return await _link_directed_input_receipt(owner_id, directed_input, receipt_id)


async def _directed_input_receipt_for(owner_id: int, target_session, client_request_id: str) -> str | None:
    from zerg.services.live_session_inputs import LiveInputReceiptUnavailable
    from zerg.services.live_session_inputs import load_live_input_receipt_by_client_request

    try:
        receipt = await load_live_input_receipt_by_client_request(
            owner_id=owner_id,
            session_id=target_session.id,
            client_request_id=client_request_id,
        )
    except LiveInputReceiptUnavailable as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={
                "code": "input_receipt_unknown",
                "message": "The server could not confirm directed input delivery; retry with the same client_request_id.",
            },
        ) from exc
    return receipt.id if receipt is not None else None


async def _link_directed_input_receipt(owner_id: int, directed_input: dict[str, Any], receipt_id: str | None) -> dict[str, Any]:
    if receipt_id is None:
        return directed_input
    result = await _directed_input_call(
        "directed_input.link_receipt.v2",
        {
            "owner_id": owner_id,
            "directed_input_id": int(directed_input["id"]),
            "input_receipt_id": receipt_id,
            "observed_at": datetime.now(timezone.utc).isoformat(),
        },
    )
    updated = result.get("directed_input")
    return updated if isinstance(updated, dict) else directed_input


def _require_directed_input_target_allowed(source_session, target_session) -> None:
    """A session may address peers on its own machine or in its own project.

    Coordination authority is one session's token, and a prompt-injected agent
    holds it. Without a boundary it could steer any of the owner's sessions on
    any machine, including ones unrelated to its work. Peers on the same
    machine, or working in the same project (the cross-machine coworker case),
    stay reachable; everything else is refused. Replies skip this check: the
    target already addressed the replier.
    """

    source_device = str(getattr(source_session, "device_id", "") or "").strip()
    target_device = str(getattr(target_session, "device_id", "") or "").strip()
    if source_device and source_device == target_device:
        return
    source_project = str(getattr(source_session, "project", "") or "").strip()
    target_project = str(getattr(target_session, "project", "") or "").strip()
    if source_project and source_project == target_project:
        return
    raise HTTPException(
        status_code=status.HTTP_403_FORBIDDEN,
        detail={
            "code": "directed_input_target_not_allowed",
            "message": "A session can only send input to sessions on its own machine or in its own project.",
        },
    )


async def _create_directed_input_for_actor(
    *,
    owner_id: int,
    source_session,
    target_session_id: UUID,
    text: str,
    client_request_id: str,
    reply_to_id: int | None,
) -> dict[str, Any]:
    from zerg.services.live_control_catalog import load_live_control_session_snapshot

    try:
        target_session = load_live_control_session_snapshot(target_session_id, owner_id=owner_id)
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    if target_session is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Target session not found")
    if reply_to_id is None:
        _require_directed_input_target_allowed(source_session, target_session)
    created = await _directed_input_call(
        "directed_input.create.v2",
        {
            "owner_id": owner_id,
            "source_session_id": str(source_session.id),
            "target_session_id": str(target_session_id),
            "text": text,
            "reply_to_id": reply_to_id,
            "client_request_id": client_request_id,
            "created_at": datetime.now(timezone.utc).isoformat(),
        },
    )
    directed_input = created.get("directed_input")
    if not isinstance(directed_input, dict):
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="Invalid directed input response")
    if directed_input.get("input_receipt") is None:
        directed_input = await _attempt_directed_input_delivery(
            owner_id=owner_id,
            sender_session=source_session,
            target_session=target_session,
            directed_input=directed_input,
        )
    return _with_delivery_facts(directed_input)


def _with_delivery_facts(directed_input: dict[str, Any]) -> dict[str, Any]:
    from zerg.services.directed_input_envelope import describe_directed_input_delivery
    from zerg.services.live_session_inputs import MAX_DELIVERY_AGE

    return {
        **directed_input,
        "delivery": describe_directed_input_delivery(directed_input, max_delivery_age=MAX_DELIVERY_AGE),
    }


@router.post("/directed-inputs", status_code=status.HTTP_201_CREATED)
async def create_directed_input(
    request: Request,
    payload: DirectedInputCreate,
    db: Session | None = Depends(no_request_db),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, Any]:
    """Persist attributed input for another session, then deliver when safe."""

    source_session = _resolve_directed_input_actor(
        db=db,
        request=request,
        token=_auth,
    )
    return await _create_directed_input_for_actor(
        owner_id=owner_id_from_caller(_auth),
        source_session=source_session,
        target_session_id=payload.target_session_id,
        text=payload.text,
        client_request_id=payload.client_request_id,
        reply_to_id=None,
    )


@router.get("/directed-inputs")
async def list_directed_inputs(
    request: Request,
    direction: str = Query("inbound", description="Direction: inbound|outbound|all"),
    after_id: int = Query(0, ge=0, description="Return inputs after this stable id cursor"),
    limit: int = Query(50, ge=1, le=200, description="Max results"),
    db: Session | None = Depends(no_request_db),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, Any]:
    """Recover durable directed input for the authenticated current session."""

    if direction not in {"inbound", "outbound", "all"}:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="direction must be inbound, outbound, or all")
    actor_session = _resolve_directed_input_actor(db=db, request=request, token=_auth)
    result = await _directed_input_call(
        "directed_input.list.v2",
        {
            "owner_id": owner_id_from_caller(_auth),
            "session_id": str(actor_session.id),
            "direction": direction,
            "after_id": after_id,
            "limit": limit,
        },
    )
    directed_inputs = result.get("directed_inputs")
    if not isinstance(directed_inputs, list):
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="Invalid directed input response")
    return {
        "directed_inputs": [_with_delivery_facts(item) if isinstance(item, dict) else item for item in directed_inputs],
        "next_cursor": int(result.get("next_cursor") or after_id),
    }


@router.post("/directed-inputs/{directed_input_id}/reply", status_code=status.HTTP_201_CREATED)
async def reply_to_directed_input(
    directed_input_id: int,
    request: Request,
    payload: DirectedInputReply,
    db: Session | None = Depends(no_request_db),
    _auth: object = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, Any]:
    """Reply to an inbound directed input without copying a session id."""

    source_session = _resolve_directed_input_actor(db=db, request=request, token=_auth)
    owner_id = owner_id_from_caller(_auth)
    parent_result = await _directed_input_call(
        "directed_input.read.v2",
        {"owner_id": owner_id, "directed_input_id": directed_input_id},
    )
    parent = parent_result.get("directed_input")
    if not isinstance(parent, dict):
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail="Invalid directed input response")
    if str(parent.get("target_session_id")) != str(source_session.id):
        raise HTTPException(status_code=status.HTTP_403_FORBIDDEN, detail="Only the target session can reply")
    return await _create_directed_input_for_actor(
        owner_id=owner_id,
        source_session=source_session,
        target_session_id=UUID(str(parent["source_session_id"])),
        text=payload.text,
        client_request_id=payload.client_request_id,
        reply_to_id=directed_input_id,
    )
