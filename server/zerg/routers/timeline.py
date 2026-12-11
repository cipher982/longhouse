"""Browser-owned timeline/session archive API routes.

This router is the cookie-auth presentation veneer for user-facing clients.
Most per-session inspection routes intentionally delegate into the canonical
``/api/agents/*`` service layer so browser and machine reads do not drift.
The browser-specific behavior that remains here is thread-card timeline
listing/streaming.
"""

from __future__ import annotations

import asyncio
import json
import logging
from datetime import datetime
from datetime import timezone
from time import monotonic
from typing import Literal
from typing import Optional
from uuid import UUID

from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import Query
from fastapi import Request
from fastapi import Response
from sqlalchemy.orm import Session
from sqlalchemy.orm import sessionmaker
from sse_starlette.sse import EventSourceResponse

from zerg.auth.caller import Caller
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.browser_auth import get_current_browser_caller
from zerg.dependencies.browser_auth import get_current_browser_caller_short_lived
from zerg.dependencies.browser_auth import require_current_browser_user_short_lived
from zerg.dependencies.rate_limit import enforce_account_limit
from zerg.dependencies.rate_limit import limit_per_account
from zerg.dependencies.request_db import no_request_db
from zerg.middleware.request_timeout import ARCHIVE_READ_TIMEOUT_SECONDS
from zerg.routers import agents_search as _search_router
from zerg.routers import agents_sessions as _sessions_router
from zerg.routers.backpressure import catalog_read_unavailable
from zerg.schemas.machines import ImportStatusResponse
from zerg.schemas.machines import MachineDirectoryResponse
from zerg.schemas.machines import MachineModelsResponse
from zerg.schemas.machines import MachinesSummaryResponse
from zerg.schemas.machines import WorkspaceSuggestion
from zerg.schemas.machines import WorkspaceSuggestionsResponse
from zerg.services import transcript_reads
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.catalog_read_gateway import enrolled_machines
from zerg.services.catalog_read_gateway import machine_workspaces
from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.import_status import read_import_status
from zerg.services.live_catalog_timeline import list_live_catalog_sessions
from zerg.services.live_catalog_timeline import list_live_catalog_timeline
from zerg.services.live_catalog_timeline import read_live_catalog_session
from zerg.services.live_catalog_timeline import read_live_catalog_sessions
from zerg.services.live_catalog_timeline import stream_live_catalog_timeline
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.machine_models import machine_model_choices
from zerg.services.machines_directory import recent_provider_order
from zerg.services.machines_directory_stream import machines_directory_response
from zerg.services.machines_directory_stream import stream_machines_directory
from zerg.services.machines_summary import build_machines_summary
from zerg.services.session_listing import SessionListingError
from zerg.services.session_listing import resolve_search_days_back
from zerg.services.session_resume import SessionResumeIntentResponse
from zerg.services.session_resume import build_session_resume_intent
from zerg.services.session_views import FiltersResponse
from zerg.services.session_views import MachineSearchCoverage
from zerg.services.session_views import MachineSearchLaneFailure
from zerg.services.session_views import RecallContextResponse
from zerg.services.session_views import RecallMatch
from zerg.services.session_views import RecallResponse
from zerg.services.session_views import SemanticSearchResponse
from zerg.services.session_views import SessionEventBodiesResponse
from zerg.services.session_views import SessionMobileTailResponse
from zerg.services.session_views import SessionPreferencesResponse
from zerg.services.session_views import SessionPreferencesUpdateRequest
from zerg.services.session_views import SessionPreviewMessage
from zerg.services.session_views import SessionPreviewResponse
from zerg.services.session_views import SessionResponse
from zerg.services.session_views import SessionsSummaryResponse
from zerg.services.session_views import SessionSummaryResponse
from zerg.services.session_views import SessionThreadResponse
from zerg.services.session_views import SessionTurnIndexResponse
from zerg.services.session_workspace_revision import load_session_workspace_revision
from zerg.services.storage_v2_export import build_storage_v2_raw_export
from zerg.services.storage_v2_turn_index import read_session_turn_index
from zerg.services.storage_v2_workspace import build_storage_v2_projection
from zerg.services.storage_v2_workspace import build_storage_v2_workspace
from zerg.services.storage_v2_workspace import read_storage_v2_event_bodies
from zerg.services.storage_v2_workspace import transcript_revision as transcript_revision_of
from zerg.services.timeline_session_listing import TimelineSessionCardResponse
from zerg.services.timeline_session_listing import TimelineSessionListParams
from zerg.services.timeline_session_listing import TimelineSessionsListResponse
from zerg.services.timeline_session_stream import validate_timeline_stream_contract
from zerg.services.transcript_lite import DETAIL_FULL
from zerg.services.transcript_lite import DETAIL_MODES
from zerg.services.transcript_lite import lite_projection
from zerg.speed.ledger import earliest_publish
from zerg.speed.ledger import observe_push
from zerg.utils.server_timing import ServerTimingRecorder

logger = logging.getLogger(__name__)

router = APIRouter(
    prefix="/timeline",
    tags=["timeline"],
    dependencies=[Depends(get_current_browser_caller), Depends(require_single_tenant)],
)
timeline_stream_router = APIRouter(
    prefix="/timeline",
    tags=["timeline"],
    dependencies=[Depends(require_current_browser_user_short_lived), Depends(require_single_tenant)],
)

_SEARCH_RESULT_HYDRATION_BATCH_SIZE = 20


async def _search_storage_v2_timeline(
    *,
    owner_id: int,
    params: TimelineSessionListParams,
) -> TimelineSessionsListResponse:
    """Rank sessions with the lanes the caller named, then project timeline cards.

    Lane policy lives in ``agents_search.search_session_matches`` so the browser
    read and the machine read cannot answer the same `mode` differently. This
    function owns only the browser projection: which hits survive the visibility
    policy, and what a card looks like.
    """

    degraded: list[MachineSearchLaneFailure] = []
    matches, lanes = await _search_router.search_session_matches(
        owner_id=owner_id,
        query=str(params.query),
        project=params.project,
        provider=params.provider,
        environment=params.environment,
        days_back=params.days_back,
        include_test=params.include_test,
        include_automation=params.include_automation,
        device_id=params.device_id,
        mode=params.mode or "lexical",
        limit=params.limit + params.offset,
        timeout_seconds=ARCHIVE_READ_TIMEOUT_SECONDS,
        degraded=degraded,
    )

    # Rank order is the answer, so it is preserved through hydration rather than
    # recovered from it. Two lanes can name the same session, and an id the
    # index returned but the catalog cannot project costs its own row.
    match_by_session: dict[str, RecallMatch] = {}
    ordered_ids: list[UUID] = []
    for match in matches:
        if match.session_id in match_by_session:
            continue
        try:
            session_id = UUID(match.session_id)
        except ValueError:
            continue
        match_by_session[match.session_id] = match
        ordered_ids.append(session_id)

    projected: dict[str, SessionResponse] = {}
    for start in range(0, len(ordered_ids), _SEARCH_RESULT_HYDRATION_BATCH_SIZE):
        batch = ordered_ids[start : start + _SEARCH_RESULT_HYDRATION_BATCH_SIZE]
        for session, _provider_alias, _commit_seq in await asyncio.to_thread(
            read_live_catalog_sessions,
            batch,
            owner_id=owner_id,
        ):
            if session is not None:
                projected[str(session.id)] = session

    cards: list[TimelineSessionCardResponse] = []
    for session_id in ordered_ids:
        session = projected.get(str(session_id))
        if session is None:
            continue
        if session.user_hidden_from_timeline:
            continue
        if not params.include_test and session.environment in {"test", "e2e"}:
            continue
        if params.hide_autonomous and session.user_messages <= 0:
            continue
        match = match_by_session[str(session_id)]
        session = session.model_copy(
            update={
                "match_event_id": str(match.match_event_id) if match.match_event_id is not None else None,
                "match_snippet": match.evidence,
                "match_score": match.score,
            }
        )
        cards.append(
            TimelineSessionCardResponse(
                thread_id=session.id,
                timeline_anchor_at=session.timeline_anchor_at,
                head=session,
                continuation_count=1,
                started_origin_label=session.origin_label or session.environment,
                head_origin_label=session.origin_label or session.environment,
            )
        )
    page = cards[params.offset : params.offset + params.limit]
    # Use the same index/projector summary as the machine API so browser search
    # hits and misses cannot hide an in-progress rebuild.
    coverage = None
    raw_coverage = await _search_router.read_search_coverage(owner_id=owner_id)
    if raw_coverage is not None:
        try:
            coverage = MachineSearchCoverage.model_validate(raw_coverage)
        except ValueError:
            pass
    return TimelineSessionsListResponse(
        sessions=page,
        total=len(cards),
        has_real_sessions=bool(cards),
        lanes=lanes,
        degraded=degraded,
        coverage=coverage,
    )


def _browser_owner_id(caller: Caller) -> int:
    return caller.owner_id


@router.get("/machines", response_model=MachineDirectoryResponse)
def list_browser_machines(
    current_user=Depends(get_current_browser_caller),
) -> MachineDirectoryResponse:
    """Browser machines directory. Same body shape as ``/api/agents/machines``."""
    owner_id = int(current_user.owner_id)
    try:
        enrollments = enrolled_machines(owner_id).get("enrollments", [])
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    return machines_directory_response(
        owner_id=owner_id,
        enrollments=enrollments,
        provider_order=recent_provider_order(owner_id),
    )


def _read_enrollments(owner_id: int) -> list[dict]:
    return enrolled_machines(owner_id).get("enrollments", [])


@timeline_stream_router.get("/machines/stream")
async def stream_browser_machines(
    request: Request,
    caller: Caller = Depends(get_current_browser_caller_short_lived),
) -> EventSourceResponse:
    """Push ``/timeline/machines`` as machines connect, change readiness or drop.

    Event ``machines`` carries the same body as the REST read: a snapshot on
    connect, then one whenever the directory changes.
    """
    return EventSourceResponse(
        stream_machines_directory(request, owner_id=caller.owner_id, read_enrollments=_read_enrollments),
        ping=15,
    )


@router.get("/machines/summary", response_model=MachinesSummaryResponse)
def list_browser_machine_summaries(
    days: int = Query(14, ge=1, le=30, description="Activity window in local calendar days, today included"),
    utc_offset_minutes: int = Query(0, ge=-840, le=840, description="Caller's local offset east of UTC, for day buckets"),
    current_user=Depends(get_current_browser_caller),
) -> MachinesSummaryResponse:
    """Browser Machines surface. Same body shape as ``/api/agents/machines/summary``."""
    try:
        return build_machines_summary(owner_id=int(current_user.owner_id), days=days, utc_offset_minutes=utc_offset_minutes)
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc


@router.get("/machines/import-status", response_model=ImportStatusResponse)
async def get_browser_import_status(current_user=Depends(get_current_browser_caller)) -> ImportStatusResponse:
    """Browser import panel. Same body shape as ``/api/agents/machines/import-status``."""
    try:
        return await read_import_status(owner_id=int(current_user.owner_id))
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc


@router.get("/machines/{device_id}/workspaces", response_model=WorkspaceSuggestionsResponse)
def list_browser_machine_workspaces(
    device_id: str,
    limit: int = Query(12, ge=1, le=50, description="Max ranked workspaces to return"),
    days_back: int = Query(180, ge=1, le=180, description="Lookback window for recent sessions"),
    current_user=Depends(get_current_browser_caller),
) -> WorkspaceSuggestionsResponse:
    """Browser launch-picker workspaces. Same body shape as ``/api/agents/machines/{id}/workspaces``."""
    owner_id = int(current_user.owner_id)
    try:
        payload = machine_workspaces(
            owner_id=owner_id,
            device_id=device_id,
            limit=limit,
            days_back=days_back,
        )
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    return WorkspaceSuggestionsResponse(
        device_id=device_id,
        workspaces=[WorkspaceSuggestion(**item) for item in payload.get("workspaces", [])],
    )


@router.get("/machines/{device_id}/models", response_model=MachineModelsResponse)
def list_browser_machine_models(
    device_id: str,
    limit: int = Query(12, ge=1, le=50, description="Max history rows per provider"),
    current_user=Depends(get_current_browser_caller),
) -> MachineModelsResponse:
    """Every provider's picker models for one machine. Clients keep it and revalidate in the background."""
    return machine_model_choices(
        get_machine_control_channel_registry(),
        owner_id=int(current_user.owner_id),
        device_id=device_id,
        limit=limit,
    )


@router.get(
    "/sessions/semantic",
    response_model=SemanticSearchResponse,
    dependencies=[Depends(limit_per_account("browser-search", limit=120, window_seconds=60))],
)
async def semantic_search_timeline_sessions(
    response: Response = None,
    query: str = Query(..., description="Search query"),
    project: Optional[str] = Query(None, description="Filter by project"),
    provider: Optional[str] = Query(None, description="Filter by provider"),
    environment: Optional[str] = Query(None, description="Filter by environment (production, development, test, e2e)"),
    include_test: bool = Query(False, description="Include test/e2e sessions"),
    device_id: Optional[str] = None,
    days_back: Optional[int] = Query(None, ge=1, le=3650, description="Days to look back. Omit to search all indexed history."),
    limit: int = Query(10, ge=1, le=50, description="Max results"),
    context_mode: str = Query("forensic", description="Context projection mode: forensic|active_context"),
    current_user=Depends(get_current_browser_caller),
):
    timing = ServerTimingRecorder(surface="search")
    if context_mode != "forensic":
        raise HTTPException(
            status_code=422,
            detail={
                "code": "search_mode_unsupported",
                "message": "Storage-v2 search does not yet project active-context boundaries.",
            },
        )
    with timing.span("search_query"):
        sessions = await _search_router.search_storage_v2_semantic_sessions(
            owner_id=int(current_user.owner_id),
            query=query,
            project=project,
            provider=provider,
            environment=environment,
            include_test=include_test,
            device_id=device_id,
            days_back=days_back,
            limit=limit,
        )
    result = SemanticSearchResponse(sessions=sessions, total=len(sessions), has_real_sessions=bool(sessions))
    timing.apply(response)
    return result


@router.get(
    "/recall/context",
    response_model=RecallContextResponse,
    response_model_exclude_none=True,
    dependencies=[Depends(limit_per_account("browser-search", limit=120, window_seconds=60))],
)
async def recall_timeline_context(
    request: Request,
    ref: str = Query(...),
    before: int = Query(2, ge=0, le=5),
    after: int = Query(2, ge=0, le=5),
    max_content_bytes: int = Query(1_200, ge=200, le=4_000),
    current_user=Depends(get_current_browser_caller),
) -> RecallContextResponse:
    return await _search_router.recall_context(
        request=request,
        ref=ref,
        before=before,
        after=after,
        max_content_bytes=max_content_bytes,
        _auth=current_user,
        _single=None,
    )


@router.get(
    "/recall",
    response_model=RecallResponse,
    response_model_exclude_none=True,
    dependencies=[Depends(limit_per_account("browser-search", limit=120, window_seconds=60))],
)
async def recall_timeline_sessions(
    request: Request,
    response: Response,
    query: str = Query(..., description="What to search for"),
    project: Optional[str] = Query(None, description="Filter by project"),
    provider: Optional[str] = Query(None, description="Filter by provider"),
    include_test: bool = Query(False, description="Include test/e2e sessions"),
    include_automation: bool = Query(False, description="Include automation sessions in otherwise default-hidden results"),
    since_days: Optional[int] = Query(None, ge=1, le=3650, description="Days to look back. Omit to search all indexed history."),
    max_results: int = Query(5, ge=1, le=10, description="Max search-result cards"),
    mode: Literal["auto", "lexical", "semantic"] = Query(
        "auto",
        description="Recall lane: auto fuses lexical and semantic; lexical and semantic run one lane only.",
    ),
    current_user=Depends(get_current_browser_caller),
):
    # The browser is a presentation client of the canonical machine surface.
    # Keeping a second lexical-only implementation here made the web panel's
    # "search by meaning" claim false even while /api/agents/recall served the
    # local dense lane correctly. Delegate with the browser user's owner scope;
    # typed coverage/unavailability failures must reach the UI unchanged.
    return await _search_router.recall_sessions(
        request=request,
        response=response,
        query=query,
        project=project,
        provider=provider,
        include_test=include_test,
        since_days=since_days,
        max_results=max_results,
        include_automation=include_automation,
        mode=mode,
        _auth=current_user,
        _single=None,
    )


@router.get("/sessions", response_model=TimelineSessionsListResponse)
async def list_timeline_sessions(
    response: Response,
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
    include_hidden: bool = Query(
        False,
        description="Include user-hidden and automation-hidden sessions (View All mode)",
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
    query: Optional[str] = Query(None, description="Search query for content"),
    limit: int = Query(20, ge=1, description="Max results (server clamps to 100)"),
    offset: int = Query(0, ge=0, description="Offset for pagination"),
    sort: Optional[str] = Query(
        None,
        description="Sort order: relevance|recency|balanced. Default: recency if no query, relevance if query present.",
    ),
    mode: Optional[str] = Query("lexical", description="Search mode: lexical|semantic|hybrid. Default: lexical."),
    context_mode: str = Query("forensic", description="Context projection mode: forensic|active_context"),
    current_user=Depends(get_current_browser_caller),
):
    if query:
        enforce_account_limit("browser-search", current_user, limit=120, window_seconds=60)
    effective_limit = min(limit, 100)
    response.headers["X-Limit-Cap"] = "100"
    timing = ServerTimingRecorder(surface="timeline")
    params = TimelineSessionListParams(
        project=project,
        provider=provider,
        environment=environment,
        include_test=include_test,
        hide_autonomous=hide_autonomous,
        include_automation=include_automation,
        device_id=device_id,
        include_hidden=include_hidden,
        days_back=resolve_search_days_back(days_back, has_query=bool(query)),
        query=query,
        limit=effective_limit,
        offset=offset,
        sort=sort,
        mode=mode,
        context_mode=context_mode,
    )
    try:
        with timing.span("catalog_search" if query else "catalog_list"):
            if query:
                result = await _search_storage_v2_timeline(
                    owner_id=int(current_user.owner_id),
                    params=params,
                )
            else:
                result = await asyncio.to_thread(
                    list_live_catalog_timeline,
                    params=params,
                    owner_id=int(current_user.owner_id),
                )
        timing.apply(response)
        return result
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    except ValueError:
        raise


@timeline_stream_router.get("/sessions/stream")
async def stream_timeline_sessions(
    request: Request,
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
        description="Include Hatch automation sessions in otherwise default-hidden streams",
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
    query: Optional[str] = Query(None, description="Search query for content"),
    include_hidden: bool = Query(
        False,
        description="Include user-hidden and automation-hidden sessions (View All mode)",
    ),
    limit: int = Query(20, ge=1, description="Max results (server clamps to 100)"),
    offset: int = Query(0, ge=0, description="Offset for pagination"),
    sort: Optional[str] = Query(
        None,
        description="Sort order: relevance|recency|balanced. Default: recency if no query, relevance if query present.",
    ),
    mode: Optional[str] = Query("lexical", description="Search mode: lexical|semantic|hybrid. Default: lexical."),
    context_mode: str = Query("forensic", description="Context projection mode: forensic|active_context"),
    skip_initial_replay: bool = Query(
        False,
        description="When true, subscribe without immediately replaying the already-fresh default timeline snapshot.",
    ),
    caller: Caller = Depends(get_current_browser_caller_short_lived),
) -> EventSourceResponse:
    try:
        validate_timeline_stream_contract(query=query, sort=sort, mode=mode)
    except SessionListingError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc

    effective_limit = min(limit, 100)
    params = TimelineSessionListParams(
        project=project,
        provider=provider,
        environment=environment,
        include_test=include_test,
        hide_autonomous=hide_autonomous,
        include_automation=include_automation,
        device_id=device_id,
        days_back=resolve_search_days_back(days_back, has_query=bool(query)),
        query=query,
        limit=effective_limit,
        offset=offset,
        sort=sort,
        include_hidden=include_hidden,
        mode=mode,
        context_mode=context_mode,
    )

    stream = stream_live_catalog_timeline(
        request,
        params=params,
        skip_initial_replay=skip_initial_replay,
        owner_id=caller.owner_id,
        last_event_id=request.headers.get("last-event-id"),
    )
    sse_response = EventSourceResponse(stream)
    sse_response.headers["X-Limit-Cap"] = "100"
    return sse_response


@router.get("/sessions/summary", response_model=SessionsSummaryResponse)
async def list_timeline_session_summaries(
    response: Response,
    project: Optional[str] = Query(None, description="Filter by project"),
    provider: Optional[str] = Query(None, description="Filter by provider"),
    environment: Optional[str] = Query(None, description="Filter by environment (production, development, test, e2e)"),
    include_test: bool = Query(False, description="Include test/e2e sessions (default: False)"),
    device_id: Optional[str] = Query(None, description="Filter by device ID"),
    days_back: Optional[int] = Query(
        None,
        ge=1,
        le=3650,
        description=(
            "Days to look back. Omit with a query to search all indexed history; omit without a query for the default recent window."
        ),
    ),
    query: Optional[str] = Query(None, description="Search query for content"),
    limit: int = Query(20, ge=1, description="Max results (server clamps to 100)"),
    offset: int = Query(0, ge=0, description="Offset for pagination"),
    hide_autonomous: bool = Query(
        True,
        description="Hide autonomous sessions (Task sub-agents and sessions with no user messages)",
    ),
    include_automation: bool = Query(
        False,
        description="Include Hatch automation sessions in otherwise default-hidden summaries",
    ),
    current_user=Depends(get_current_browser_caller),
):
    effective_limit = min(limit, 100)
    response.headers["X-Limit-Cap"] = "100"
    params = TimelineSessionListParams(
        project=project,
        provider=provider,
        environment=environment,
        include_test=include_test,
        hide_autonomous=hide_autonomous,
        include_automation=include_automation,
        device_id=device_id,
        days_back=resolve_search_days_back(days_back, has_query=bool(query)),
        query=query,
        limit=effective_limit,
        offset=offset,
        sort=None,
        mode="lexical",
        context_mode="forensic",
    )
    if query:
        searched = await _search_storage_v2_timeline(owner_id=int(current_user.owner_id), params=params)
        listed_sessions = [card.head for card in searched.sessions]
        listed_total = searched.total
    else:
        listed = await asyncio.to_thread(
            list_live_catalog_sessions,
            params=params,
            owner_id=int(current_user.owner_id),
        )
        listed_sessions = listed.sessions
        listed_total = listed.total
    summaries = []
    for session in listed_sessions:
        ended_at = session.ended_at
        duration_end = ended_at or session.last_activity_at or session.started_at
        duration = int((duration_end - session.started_at).total_seconds() // 60)
        summaries.append(
            SessionSummaryResponse(
                id=session.id,
                project=session.project,
                provider=session.provider,
                cwd=session.cwd,
                git_branch=session.git_branch,
                started_at=session.started_at,
                ended_at=ended_at,
                duration_minutes=max(0, duration),
                turn_count=session.user_messages,
                last_user_message=session.first_user_message,
                last_ai_message=(session.transcript_preview.text if session.transcript_preview else None),
            )
        )
    return SessionsSummaryResponse(sessions=summaries, total=listed_total)


@router.get("/sessions/{session_id}/preview", response_model=SessionPreviewResponse)
async def preview_timeline_session(
    session_id: UUID,
    last_n: int = Query(6, ge=2, le=20, description="Number of messages to return"),
    current_user=Depends(get_current_browser_caller),
):
    workspace = await build_storage_v2_workspace(
        session_id=session_id,
        owner_id=int(current_user.owner_id),
        branch_mode="head",
        limit=last_n,
    )
    if workspace is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    projection = workspace["projection"]
    messages = [
        SessionPreviewMessage(
            role=item["event"]["role"],
            content=str(item["event"].get("content_text") or item["event"].get("tool_output_text") or ""),
            timestamp=item["event"]["timestamp"],
        )
        for item in projection["items"]
        if item.get("kind") == "event" and item.get("event") and item["event"].get("role") in {"user", "assistant"}
    ]
    return SessionPreviewResponse(id=str(session_id), messages=messages, total_messages=projection["total"])


@router.get("/filters", response_model=FiltersResponse)
async def get_timeline_filters(
    response: Response,
    days_back: Optional[int] = Query(
        None,
        ge=1,
        le=3650,
        description="Days to look back for distinct values. Omit for the listing's default window (all history on a demo corpus).",
    ),
    include_hidden: bool = Query(False, description="Include hidden and automation sessions in filter values"),
    current_user=Depends(get_current_browser_caller),
):
    response.headers["Cache-Control"] = "private, max-age=60"
    if days_back is None:
        # The same window an unfiltered listing uses, so every listed session's
        # project, provider and machine is offered.
        days_back = resolve_search_days_back(None, has_query=False)

    from collections import Counter

    project_counts: Counter[str] = Counter()
    project_recency: dict[str, datetime] = {}
    provider_counts: Counter[str] = Counter()
    machine_counts: Counter[str] = Counter()

    min_dt = datetime.min.replace(tzinfo=timezone.utc)

    for offset in range(0, 300, 100):
        listed = await asyncio.to_thread(
            list_live_catalog_sessions,
            params=TimelineSessionListParams(
                project=None,
                provider=None,
                environment=None,
                include_test=include_hidden,
                hide_autonomous=not include_hidden,
                include_automation=include_hidden,
                include_hidden=include_hidden,
                device_id=None,
                days_back=days_back,
                query=None,
                limit=100,
                offset=offset,
                sort=None,
                mode="lexical",
                context_mode="forensic",
            ),
            owner_id=_browser_owner_id(current_user),
        )
        for session in listed.sessions:
            if session.project:
                project_counts[session.project] += 1
                if session.last_activity_at:
                    dt = session.last_activity_at
                    if dt.tzinfo is None:
                        dt = dt.replace(tzinfo=timezone.utc)
                    if session.project not in project_recency or dt > project_recency[session.project]:
                        project_recency[session.project] = dt
            if session.provider:
                provider_counts[session.provider] += 1
            if session.device_id:
                machine_counts[session.device_id] += 1
        if offset + len(listed.sessions) >= listed.total or not listed.sessions:
            break

    ranked_projects = sorted(
        project_counts.keys(),
        key=lambda p: (project_counts[p], project_recency.get(p, min_dt)),
        reverse=True,
    )
    ranked_providers = sorted(provider_counts.keys(), key=lambda p: provider_counts[p], reverse=True)
    ranked_machines = sorted(machine_counts.keys(), key=lambda m: machine_counts[m], reverse=True)

    return FiltersResponse(
        projects=ranked_projects[:25],
        providers=ranked_providers,
        machines=ranked_machines,
    )


@router.patch("/sessions/{session_id}/preferences", response_model=SessionPreferencesResponse)
async def patch_timeline_session_preferences(
    session_id: UUID,
    body: SessionPreferencesUpdateRequest,
    db: Session | None = Depends(no_request_db),
    current_user=Depends(get_current_browser_caller),
):
    return await _sessions_router.patch_session_preferences(
        session_id=session_id,
        body=body,
        db=db,
        owner_id=int(current_user.owner_id),
        _single=None,
    )


@router.get("/sessions/{session_id}", response_model=SessionResponse)
def get_timeline_session(
    session_id: UUID,
    response: Response,
    db: Session | None = Depends(_sessions_router.session_detail_db_dependency),
    current_user=Depends(get_current_browser_caller),
):
    # Deliberately not the machine route: that one narrows the payload to the
    # archival projection an agent needs, and the browser needs the control and
    # presentation state this drops.
    return _sessions_router.session_detail_payload(
        session_id=session_id,
        response=response,
        db=db,
        _auth=None,
        owner_id=_browser_owner_id(current_user),
    )


@router.post("/sessions/{session_id}/resume-intent", response_model=SessionResumeIntentResponse)
def create_timeline_session_resume_intent(
    session_id: UUID,
    response: Response,
    db: Session | None = Depends(_sessions_router.session_detail_db_dependency),
    current_user=Depends(get_current_browser_caller),
) -> SessionResumeIntentResponse:
    session = _sessions_router.session_detail_payload(
        session_id=session_id,
        response=response,
        db=db,
        _auth=None,
        owner_id=_browser_owner_id(current_user),
    )
    return build_session_resume_intent(session)


@router.get("/sessions/{session_id}/thread", response_model=SessionThreadResponse)
async def get_timeline_session_thread(
    session_id: UUID,
    response: Response,
    current_user=Depends(get_current_browser_caller),
):
    owner_id = _browser_owner_id(current_user)
    session, _provider_alias, commit_seq = read_live_catalog_session(
        session_id,
        owner_id=owner_id,
    )
    if session is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    response.headers["X-Catalog-Commit-Seq"] = commit_seq
    return SessionThreadResponse(
        root_session_id=str(session_id),
        head_session_id=str(session_id),
        sessions=[session],
    )


_SUBAGENTS_CATALOG_TIMEOUT_SECONDS = 4.25


@router.get("/sessions/{session_id}/subagents")
async def get_timeline_session_subagents(
    session_id: UUID,
    current_user=Depends(get_current_browser_caller),
) -> dict:
    """Workers this session spawned (browser-auth mirror of the machine route).

    Hidden from the timeline by design; this is how they stay reachable from the
    tool call that spawned them.
    """

    owner_id = getattr(current_user, "id", None)
    if owner_id is None:
        raise HTTPException(status_code=400, detail="owner-scoped request required")
    catalog = get_catalogd_client()
    if catalog is None:
        raise HTTPException(
            status_code=503,
            detail={"code": "catalog_unavailable", "message": "The live catalog is unavailable."},
        )
    try:
        return await catalog.call(
            "session.subagents.list.v2",
            {"session_id": str(session_id), "owner_id": str(owner_id)},
            # The detail page's other reads get 4.25 s. With the 1 s default a
            # busy two-slot read lane (a workspace read holds a slot for about
            # a second during a turn) outlasted the busy retries and 503'd.
            timeout_seconds=_SUBAGENTS_CATALOG_TIMEOUT_SECONDS,
        )
    except (CatalogRemoteError, CatalogUnavailable) as exc:
        raise HTTPException(
            status_code=503,
            detail={"code": "catalog_unavailable", "message": "The live catalog is unavailable."},
        ) from exc


@router.get("/sessions/{session_id}/events")
async def get_timeline_session_events(
    session_id: UUID,
    response: Response,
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
    cursor: Optional[str] = Query(None, description="Exclusive storage-v2 cursor for the next older page"),
    current_user=Depends(get_current_browser_caller),
):
    timing = ServerTimingRecorder(surface="session_detail")
    storage_workspace = await build_storage_v2_workspace(
        session_id=session_id,
        owner_id=int(current_user.owner_id),
        branch_mode=branch_mode,
        limit=limit,
        cursor=cursor,
        anchor=anchor,
        timing=timing,
    )
    if storage_workspace is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    projection = storage_workspace["projection"]
    role_filter = {value.strip() for value in roles.split(",") if value.strip()} if roles else None
    events = [item["event"] for item in projection["items"] if item.get("kind") == "event" and item.get("event")]
    if role_filter is not None:
        events = [event for event in events if event.get("role") in role_filter]
    if tool_name is not None:
        events = [event for event in events if event.get("tool_name") == tool_name]
    if query is not None:
        needle = query.casefold()
        events = [event for event in events if needle in str(event.get("content_text") or "").casefold()]
    result = {
        "events": events,
        "total": projection["total"],
        "branch_mode": branch_mode,
        "abandoned_events": projection["abandoned_events"],
        "generation_id": projection.get("generation_id"),
        "next_cursor": projection.get("next_cursor"),
        "has_more": projection.get("has_more", False),
    }
    timing.apply(response)
    return result


@router.get("/sessions/{session_id}/projection")
async def get_timeline_session_projection(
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
    cursor: Optional[str] = Query(
        None,
        description="Exclusive storage-v2 cursor: older events with anchor=tail, newer events (a delta) with anchor=start",
    ),
    detail: str = Query(
        "full",
        description="full sends every tool body; lite sends each as its collapsed preview (fetch full bodies from /event-bodies)",
    ),
    current_user=Depends(get_current_browser_caller),
):
    if detail not in DETAIL_MODES:
        raise HTTPException(status_code=400, detail="detail must be one of: full, lite")
    # The projection alone: the session header, HUD and checklist a full
    # workspace also builds would be thrown away here.
    projection = await build_storage_v2_projection(
        session_id=session_id,
        owner_id=int(current_user.owner_id),
        branch_mode=branch_mode,
        limit=limit,
        cursor=cursor,
        anchor=anchor,
    )
    if projection is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    return projection if detail == DETAIL_FULL else lite_projection(projection)


@router.get("/sessions/{session_id}/transcript", response_model=transcript_reads.TranscriptWindowResponse)
async def get_timeline_session_transcript(
    session_id: UUID,
    limit: int = Query(100, ge=1, le=transcript_reads.MAX_WINDOW_ROWS, description="Max rows, hidden rows included"),
    before: Optional[str] = Query(None, max_length=4096, description=transcript_reads.WINDOW_BEFORE_DESCRIPTION),
    detail: str = Query("full", description=transcript_reads.DETAIL_DESCRIPTION),
    current_user=Depends(get_current_browser_caller),
):
    """The session's stored rows: the tail, or the rows before a place (transcript-replica.md, contract 7)."""
    if detail not in DETAIL_MODES:
        raise HTTPException(status_code=400, detail="detail must be one of: full, lite")
    try:
        place = transcript_reads.decode_place(before) if before is not None else None
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    return await transcript_reads.answer(
        transcript_reads.read_window(session_id, owner_id=int(current_user.owner_id), limit=limit, before=place, detail=detail),
        session_id,
    )


@router.get("/sessions/{session_id}/transcript/changes", response_model=transcript_reads.TranscriptChangesResponse)
async def get_timeline_session_transcript_changes(
    session_id: UUID,
    since: int = Query(..., ge=0, description="The replica's revision; every row version above it is returned"),
    detail: str = Query("full", description=transcript_reads.DETAIL_DESCRIPTION),
    current_user=Depends(get_current_browser_caller),
):
    """The change set from ``since`` to now, or ``reset: true`` past one page (transcript-replica.md, contract 6)."""
    if detail not in DETAIL_MODES:
        raise HTTPException(status_code=400, detail="detail must be one of: full, lite")
    return await transcript_reads.answer(
        transcript_reads.read_changes(session_id, owner_id=int(current_user.owner_id), since=since, detail=detail),
        session_id,
    )


@router.get("/sessions/{session_id}/workspace")
async def get_timeline_session_workspace(
    session_id: UUID,
    response: Response,
    branch_mode: str = Query("head", description="Branch projection mode: head|all"),
    limit: int = Query(100, ge=1, le=1000, description="Max projected items"),
    cursor: Optional[str] = Query(None, description="Exclusive storage-v2 cursor for the next older page"),
    detail: str = Query(
        "full",
        description="full sends every tool body; lite sends each as its collapsed preview (fetch full bodies from /event-bodies)",
    ),
    include_projection: bool = Query(
        True,
        description=(
            "false skips the transcript page: the projection comes back empty and the top-level transcript_revision says "
            "whether the caller's held transcript is current. For a page that already holds its transcript."
        ),
    ),
    current_user=Depends(get_current_browser_caller),
):
    timing = ServerTimingRecorder(surface="session_detail")
    response.headers["Cache-Control"] = "no-store"
    storage_workspace = await build_storage_v2_workspace(
        session_id=session_id,
        owner_id=int(current_user.owner_id),
        branch_mode=branch_mode,
        limit=limit,
        cursor=cursor,
        timing=timing,
        detail=detail,
        include_projection=include_projection,
    )
    if storage_workspace is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    timing.apply(response)
    return storage_workspace


@router.get("/sessions/{session_id}/turn-index", response_model=SessionTurnIndexResponse)
async def get_timeline_session_turn_index(
    session_id: UUID,
    branch_mode: str = Query("head", description="Branch projection mode: head|all"),
    limit: int = Query(500, ge=1, le=5000, description="Newest turns to return"),
    current_user=Depends(get_current_browser_caller),
):
    """The newest `limit` user turns of the session, oldest first, from the catalog's turn index."""
    return await read_session_turn_index(session_id=session_id, owner_id=int(current_user.owner_id), branch_mode=branch_mode, limit=limit)


@router.get("/sessions/{session_id}/event-bodies", response_model=SessionEventBodiesResponse)
async def get_timeline_session_event_bodies(
    session_id: UUID,
    cursor: list[str] = Query(..., description="Transcript cursors of the events to return in full (repeatable, at most 20)"),
    current_user=Depends(get_current_browser_caller),
):
    """Full tool bodies for rows a lite transcript page sent as previews."""
    return await read_storage_v2_event_bodies(
        session_id=session_id,
        owner_id=int(current_user.owner_id),
        cursors=cursor,
    )


# Documented, not validated: the storage-v2 branch returns an already-serialized
# dict on a hot mobile path, so declaring `response_model` would re-validate it
# per request. `responses` publishes the schema so the iOS DTO generator and the
# SDK drift check stay anchored to the real contract.
@router.get("/sessions/{session_id}/mobile-tail", responses={200: {"model": SessionMobileTailResponse}})
async def get_timeline_session_mobile_tail(
    session_id: UUID,
    response: Response,
    branch_mode: str = Query("head", description="Branch projection mode: head|all"),
    limit: int = Query(50, ge=1, le=200, description="Max projected tail items"),
    offset: int = Query(0, ge=0, description="Items before the latest tail window"),
    snapshot_event_id: Optional[str] = Query(
        None,
        description="Previous snapshot marker for older-page drift detection",
    ),
    cursor: Optional[str] = Query(
        None,
        description="Exclusive storage-v2 cursor: older events with anchor=tail, newer events (a delta) with anchor=start",
    ),
    anchor: str = Query("tail", description="Page anchor: tail (the latest window, or older with cursor) or start (a delta after cursor)"),
    detail: str = Query(
        "full",
        description="full sends every tool body; lite sends each as its collapsed preview (fetch full bodies from /event-bodies)",
    ),
    current_user=Depends(get_current_browser_caller),
):
    timing = ServerTimingRecorder(surface="session_detail")
    response.headers["Cache-Control"] = "no-store"
    storage_workspace = await build_storage_v2_workspace(
        session_id=session_id,
        owner_id=int(current_user.owner_id),
        branch_mode=branch_mode,
        limit=limit,
        cursor=cursor,
        anchor=anchor,
        timing=timing,
        detail=detail,
    )
    if storage_workspace is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    timing.apply(response)
    return {
        "session": storage_workspace["session"],
        "projection": storage_workspace["projection"],
        "snapshot_event_id": storage_workspace["workspace_revision"]["latest_event_id"],
        "workspace_revision": storage_workspace["workspace_revision"],
        # Clients accept a delta only when the server says it read one; an older
        # server ignores `anchor` and answers with the latest window instead.
        "page_anchor": anchor,
    }


@router.get(
    "/sessions/{session_id}/export",
    dependencies=[Depends(limit_per_account("session-export", limit=30, window_seconds=60))],
)
async def export_timeline_session(
    session_id: UUID,
    branch_mode: str = Query("head", description="Branch projection mode for export: head|all"),
    current_user=Depends(get_current_browser_caller),
) -> Response:
    return await build_storage_v2_raw_export(
        session_id=session_id,
        owner_id=int(current_user.owner_id),
        branch_mode=branch_mode,
    )


# ---------------------------------------------------------------------------
# Session workspace SSE stream
# ---------------------------------------------------------------------------

WORKSPACE_STREAM_HEARTBEAT_SECONDS = 30.0
WORKSPACE_STREAM_CHANGE_WAIT_SECONDS = 5.0


def _utc_now_z() -> str:
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


def _load_workspace_signature(
    db: Session,
    session_id: UUID,
) -> tuple:
    """Lightweight signature for session workspace-visible state."""

    # The stream handshake seeds previous_sig from revision.signature and the
    # main loop compares against this helper, so this tuple shape must stay
    # identical to SessionWorkspaceRevision.signature.
    revision = load_session_workspace_revision(db, session_id)
    return revision.signature if revision is not None else ()


def _load_workspace_transcript_preview_payload(
    db: Session,
    *,
    session_id: UUID,
    latest_event_id: int | None,
    latest_event_timestamp: datetime | None,
    now: datetime,
) -> dict | None:
    """Return a hot-path transcript preview payload for the focused session."""
    from zerg.models.agents import AgentEvent
    from zerg.services.provisional_events import EVENT_ORIGIN_DURABLE
    from zerg.services.provisional_events import TranscriptPreview
    from zerg.services.provisional_events import durable_transcript_event_predicate

    # Default path reads the compact projection; the legacy observation scan is only a kill-switch fallback.
    from zerg.services.provisional_events import load_active_provisional_preview_map
    from zerg.services.session_views import build_session_transcript_preview_response

    preview = load_active_provisional_preview_map(db, [session_id]).get(str(session_id))
    if preview is None and latest_event_id:
        event = (
            db.query(AgentEvent)
            .filter(AgentEvent.id == latest_event_id)
            .filter(durable_transcript_event_predicate())
            .filter(AgentEvent.role == "assistant")
            .filter(AgentEvent.tool_name.is_(None))
            .first()
        )
        if event is not None:
            text = str(event.content_text or "").strip()
            if text:
                preview = TranscriptPreview(
                    event_id=int(event.id),
                    text=text,
                    event_origin=EVENT_ORIGIN_DURABLE,
                    timestamp=event.timestamp,
                    provisional_cursor=None,
                    provisional_complete=True,
                )
    response = build_session_transcript_preview_response(
        preview,
        last_activity_at=latest_event_timestamp,
        now=now,
    )
    if response is None or response.is_stale or not response.text.strip():
        return None
    return response.model_dump(mode="json")


def _workspace_transcript_preview_from_payload(payload: dict | None) -> dict | None:
    if not isinstance(payload, dict):
        return None
    preview = payload.get("transcript_preview")
    if not isinstance(preview, dict):
        return None
    text = str(preview.get("text") or "").strip()
    if not text or preview.get("is_stale"):
        return None
    return preview


def _workspace_server_fanout_at_ms(payload: dict | None) -> int | None:
    if not isinstance(payload, dict):
        return None
    candidate = payload.get("server_fanout_at_ms")
    return candidate if isinstance(candidate, int) else None


def _workspace_change_kind(payload: dict | None) -> str | None:
    if not isinstance(payload, dict):
        return None
    kind = payload.get("kind")
    return str(kind) if isinstance(kind, str) and kind else None


def _workspace_catalog_commit_seq(payload: dict | None) -> int | None:
    """Return the canonical catalog commit carried by a runtime wake, if any."""
    if not isinstance(payload, dict):
        return None
    candidate = payload.get("catalog_commit_seq")
    if isinstance(candidate, bool):
        return None
    if isinstance(candidate, int):
        return candidate if candidate >= 0 else None
    if isinstance(candidate, str) and candidate.isdecimal():
        parsed = int(candidate)
        return parsed if parsed >= 0 else None
    return None


def _workspace_transcript_revision(payload: dict | None) -> int | None:
    """The transcript revision an ingest wake's own commit set, if it carries one."""
    if not isinstance(payload, dict) or payload.get("kind") != "ingest":
        return None
    candidate = payload.get("transcript_revision")
    return candidate if type(candidate) is int and candidate >= 0 else None


def _workspace_wake_rows(payload: dict | None) -> str | None:
    """The encoded rows of an ingest wake, while the store still holds them."""
    from zerg.services.wake_rows import wake_rows_store

    if not isinstance(payload, dict) or payload.get("kind") != "ingest" or type(payload.get("transcript_revision")) is not int:
        return None
    return wake_rows_store().get(payload.get("rows_token"))


def _workspace_rows_skipped(payload: dict | None) -> str:
    """Why an ingest wake carries no rows: the reason ingest gave, or that they aged out."""
    if not isinstance(payload, dict):
        return "unknown"
    reason = payload.get("rows_skipped")
    if isinstance(reason, str) and reason:
        return reason
    return "expired" if payload.get("rows_token") else "no_commit"


def _with_wake_rows(data: str, rows_json: str | None) -> str:
    """Splice already-encoded rows into a frame's JSON object, so many viewers share one encoding."""
    if rows_json is None:
        return data
    return f'{data[:-1]},"rows":{rows_json}}}'


def _workspace_latest_event_ts_ms(signature: tuple) -> int | None:
    latest_event_ts = signature[6] if len(signature) > 6 else None
    if latest_event_ts is None:
        return None
    ts = latest_event_ts if latest_event_ts.tzinfo else latest_event_ts.replace(tzinfo=timezone.utc)
    return int(ts.timestamp() * 1000)


def _workspace_render_event_id(signature: tuple, transcript_preview_payload: dict | None) -> int:
    preview_id = _workspace_preview_event_id(transcript_preview_payload)
    if preview_id is not None:
        return -abs(preview_id)
    return int(signature[2] or 0)


def _workspace_render_event_ts_ms(signature: tuple, transcript_preview_payload: dict | None) -> int | None:
    preview_ts = _workspace_preview_ts_ms(transcript_preview_payload)
    if preview_ts is not None:
        return preview_ts
    return _workspace_latest_event_ts_ms(signature)


def _workspace_preview_event_id(transcript_preview_payload: dict | None) -> int | None:
    if not isinstance(transcript_preview_payload, dict):
        return None
    if transcript_preview_payload.get("event_origin") != "live_provisional":
        return None
    try:
        return int(transcript_preview_payload.get("event_id"))
    except (TypeError, ValueError):
        return None


def _workspace_preview_ts_ms(transcript_preview_payload: dict | None) -> int | None:
    if not isinstance(transcript_preview_payload, dict):
        return None
    if transcript_preview_payload.get("event_origin") != "live_provisional":
        return None
    raw = transcript_preview_payload.get("timestamp")
    if not isinstance(raw, str) or not raw.strip():
        return None
    try:
        ts = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    except ValueError:
        return None
    if ts.tzinfo is None:
        ts = ts.replace(tzinfo=timezone.utc)
    return int(ts.timestamp() * 1000)


async def _session_workspace_stream(
    request: Request,
    *,
    session_factory: sessionmaker,
    session_id: UUID,
    skip_initial: bool,
    last_event_id: int | None = None,
    known_workspace_fingerprint: str | None = None,
    stream_epoch: str | None = None,
):
    """SSE generator that emits workspace_changed when a session's data mutates.

    Subscribes to the per-session pubsub topic so wake is O(1) on publish
    instead of waking every SSE subscriber on every write. DB signature is
    still consulted as the source of truth for what changed, avoiding false
    positives from publishes that don't touch workspace-visible state.

    last_event_id: if provided, the subscription starts from ring-buffered
    events after that seq, letting reconnects catch up without a DB hit.
    """
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import topic_session

    previous_sig: tuple | None = None
    last_heartbeat = monotonic()
    bus = get_pubsub()
    topic = topic_session(str(session_id))

    yield {
        "event": "connected",
        "data": json.dumps(
            {
                "session_id": str(session_id),
                "stream_epoch": bus.stream_epoch,
                "server_now_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
            }
        ),
    }

    wait_start: float | None = None
    replay_gap = bus.replay_gap(topic, since_seq=last_event_id, stream_epoch=stream_epoch)
    # Highest pubsub seq actually consumed by this subscription. Used as the
    # SSE id: so reconnects never skip an event the client hadn't seen.
    consumed_seq: int = 0
    consumed_payload: dict | None = None
    # If the requested cursor cannot be faithfully replayed, do not send a
    # partial ring replay. The client should reconcile from durable state, then
    # stay attached for future live messages.
    subscribe_since_seq = None if replay_gap else last_event_id
    with bus.subscribe(topic, since_seq=subscribe_since_seq) as subscription:
        if skip_initial and known_workspace_fingerprint:
            with session_factory() as db:
                revision = load_session_workspace_revision(db, session_id)
            if revision is None:
                yield {
                    "event": "error",
                    "data": json.dumps({"error": "session_not_found"}),
                }
                return
            if revision.fingerprint == known_workspace_fingerprint:
                previous_sig = revision.signature
            else:
                skip_initial = False
        elif skip_initial:
            # Unsafe legacy callers do not get to skip without proving the
            # snapshot they rendered. First-party clients now send a known
            # workspace fingerprint; no-fingerprint callers get an initial
            # invalidation instead of waiting for a future pubsub wake.
            skip_initial = False

        if replay_gap:
            yield {
                "event": "replay_gap",
                "id": str(replay_gap.latest_seq) if replay_gap.latest_seq else None,
                "data": json.dumps(
                    {
                        "session_id": str(session_id),
                        "requested_seq": replay_gap.requested_seq,
                        "earliest_seq": replay_gap.earliest_seq,
                        "latest_seq": replay_gap.latest_seq,
                        "reason": replay_gap.reason,
                        "stream_epoch": replay_gap.stream_epoch or bus.stream_epoch,
                    }
                ),
            }
        while True:
            if await request.is_disconnected():
                break

            if skip_initial:
                skip_initial = False
                wait_start = monotonic()
                woke_msg = await _wait_for_session_change(subscription)
                if woke_msg:
                    consumed_seq = woke_msg.seq
                    consumed_payload = woke_msg.payload
                else:
                    consumed_payload = None
                continue

            with session_factory() as db:
                current_sig = _load_workspace_signature(db, session_id)

            if not current_sig:
                yield {
                    "event": "error",
                    "data": json.dumps({"error": "session_not_found"}),
                }
                break

            consumed_preview_payload = _workspace_transcript_preview_from_payload(consumed_payload)
            if previous_sig is not None and current_sig == previous_sig:
                if consumed_preview_payload is not None:
                    now = datetime.now(timezone.utc)
                    yield {
                        "event": "workspace_changed",
                        "id": str(consumed_seq) if consumed_seq else None,
                        "data": json.dumps(
                            {
                                "session_id": str(session_id),
                                "change_kind": _workspace_change_kind(consumed_payload),
                                "latest_event_id": _workspace_render_event_id(current_sig, consumed_preview_payload),
                                "thread_session_count": current_sig[5],
                                "detect_ms": round((monotonic() - wait_start) * 1000, 1) if wait_start else 0,
                                "latest_event_emitted_at_ms": _workspace_render_event_ts_ms(
                                    current_sig,
                                    consumed_preview_payload,
                                ),
                                "server_fanout_at_ms": _workspace_server_fanout_at_ms(consumed_payload),
                                "server_now_ms": int(now.timestamp() * 1000),
                                "pubsub_seq": consumed_seq,
                                "transcript_preview": consumed_preview_payload,
                            }
                        ),
                    }
                    last_heartbeat = monotonic()
                    wait_start = monotonic()
                    woke_msg = await _wait_for_session_change(subscription)
                    if woke_msg:
                        consumed_seq = woke_msg.seq
                        consumed_payload = woke_msg.payload
                    else:
                        consumed_payload = None
                    continue

                now = monotonic()
                if now - last_heartbeat >= WORKSPACE_STREAM_HEARTBEAT_SECONDS:
                    yield {
                        "event": "heartbeat",
                        "data": json.dumps({"timestamp": _utc_now_z()}),
                    }
                    last_heartbeat = now
                wait_start = monotonic()
                woke_msg = await _wait_for_session_change(subscription)
                if woke_msg:
                    consumed_seq = woke_msg.seq
                    consumed_payload = woke_msg.payload
                else:
                    consumed_payload = None
                continue

            old_sig = previous_sig
            previous_sig = current_sig

            detect_ms = round((monotonic() - wait_start) * 1000, 1) if wait_start else 0
            latest_event_ts = current_sig[6] if len(current_sig) > 6 else None
            latest_event_id = int(current_sig[2] or 0)
            previous_latest_event_id = int(old_sig[2] or 0) if old_sig is not None else latest_event_id
            now = datetime.now(timezone.utc)
            transcript_preview_payload = consumed_preview_payload
            live_preview_signature = current_sig[7] if len(current_sig) > 7 else None
            previous_live_preview_signature = old_sig[7] if old_sig is not None and len(old_sig) > 7 else None
            changed_durable_event = old_sig is not None and latest_event_id != previous_latest_event_id
            initial_pubsub_event = old_sig is None and consumed_seq
            durable_event_changed = bool(latest_event_id and (changed_durable_event or initial_pubsub_event))
            preview_signature_changed = live_preview_signature != previous_live_preview_signature
            live_preview_changed = bool(live_preview_signature and preview_signature_changed)
            if transcript_preview_payload is None and (live_preview_changed or durable_event_changed):
                with session_factory() as db:
                    transcript_preview_payload = _load_workspace_transcript_preview_payload(
                        db,
                        session_id=session_id,
                        latest_event_id=latest_event_id,
                        latest_event_timestamp=latest_event_ts,
                        now=now,
                    )
            server_fanout_at_ms = _workspace_server_fanout_at_ms(consumed_payload)
            # consumed_seq is the seq of the publish that woke this cycle —
            # safer than peek_latest_seq which can race ahead of our DB read.
            # On first emit before any wake (initial snapshot), fall back to 0.
            yield {
                "event": "workspace_changed",
                "id": str(consumed_seq) if consumed_seq else None,
                "data": json.dumps(
                    {
                        "session_id": str(session_id),
                        "change_kind": _workspace_change_kind(consumed_payload),
                        "latest_event_id": _workspace_render_event_id(current_sig, transcript_preview_payload),
                        "thread_session_count": current_sig[5],
                        "detect_ms": detect_ms,
                        "latest_event_emitted_at_ms": _workspace_render_event_ts_ms(
                            current_sig,
                            transcript_preview_payload,
                        ),
                        "server_fanout_at_ms": server_fanout_at_ms,
                        "server_now_ms": int(now.timestamp() * 1000),
                        "pubsub_seq": consumed_seq,
                        "transcript_preview": transcript_preview_payload,
                    }
                ),
            }

            now = monotonic()
            last_heartbeat = now

            wait_start = monotonic()
            woke_msg = await _wait_for_session_change(subscription)
            if woke_msg:
                consumed_seq = woke_msg.seq
                consumed_payload = woke_msg.payload
            else:
                consumed_payload = None


async def _wait_for_session_change(subscription):
    """Wait for a publish or a short tick. Returns the message that woke us, if any."""
    return await subscription.next_message(timeout=WORKSPACE_STREAM_CHANGE_WAIT_SECONDS)


async def _wait_for_workspace_stream_messages(session_subscription, lifecycle_subscription, *side_tasks):
    """Wait for a session or lifecycle message, or for any ``side_tasks`` to finish.

    ``side_tasks`` (pushed projection or state deltas being read) only wake the
    wait; they are never cancelled here and their results are read by the caller.
    """

    async def next_message(subscription):
        return await _wait_for_session_change(subscription)

    session_task = asyncio.create_task(next_message(session_subscription))
    lifecycle_task = asyncio.create_task(next_message(lifecycle_subscription))
    active_side = [task for task in side_tasks if task is not None and not task.done()]
    waiting = {session_task, lifecycle_task, *active_side}
    done, pending = await asyncio.wait(waiting, return_when=asyncio.FIRST_COMPLETED)
    for task in active_side:
        pending.discard(task)
    for task in pending:
        task.cancel()
    if pending:
        await asyncio.gather(*pending, return_exceptions=True)
    return (
        session_task.result() if session_task in done else None,
        lifecycle_task.result() if lifecycle_task in done else None,
    )


def _canary_workspace_marker_fields(payload: dict | None) -> dict[str, int]:
    if not isinstance(payload, dict) or payload.get("provider") != "canary" or payload.get("source") != "canary_producer":
        return {}
    canary_seq = payload.get("canary_seq")
    emitted_at_ms = payload.get("canary_emitted_at_ms")
    if type(canary_seq) is not int or canary_seq < 0 or type(emitted_at_ms) is not int or emitted_at_ms <= 0:
        return {}
    return {"canary_seq": canary_seq, "canary_emitted_at_ms": emitted_at_ms}


# A pushed transcript delta: the newest rows of the head projection, read when
# an ingest wake arrives and sent as their own `projection_delta` frame, so a
# client that asked for it applies the rows without reading them back over
# HTTP. The window overlaps what the client already holds, as its own HTTP
# delta does, so a row whose state can still change (a tool call finishing)
# arrives fresh. The read runs beside the frame loop: a catalog read in front
# of the loop once made every live preview behind it arrive seconds late.
PROJECTION_DELTA_WINDOW = 40
PROJECTION_DELTA_TIMEOUT_SECONDS = 3.0
PROJECTION_DELTA_MAX_BYTES = 256_000


async def _workspace_commit_lookup(session_id: UUID, owner_id: int) -> tuple[int | None, int | None]:
    """The live catalog commit and transcript revision to attach to a wake that carries none.

    ``(None, None)`` when the read fails: the frame goes out without them and
    an ingest frame then makes the client read to be safe.
    """
    started = monotonic()
    catalog_commit_seq: int | None = None
    revision: int | None = None
    try:
        session, _provider_alias, raw_commit_seq = await asyncio.to_thread(
            read_live_catalog_session,
            session_id,
            owner_id=owner_id,
        )
        if str(raw_commit_seq).isdecimal():
            catalog_commit_seq = int(raw_commit_seq)
        if session is not None:
            revision = transcript_revision_of(session)
    except (CatalogReadError, TypeError, ValueError):
        logger.debug("Could not attach a live catalog commit to workspace wake session=%s", session_id, exc_info=True)
    took_s = monotonic() - started
    if took_s > 0.25:
        logger.info("workspace stream commit lookup slow session=%s took_ms=%.0f", session_id, took_s * 1000)
    return catalog_commit_seq, revision


async def _workspace_projection_delta(session_id: UUID, owner_id: int, *, include_state: bool = False) -> tuple[dict | None, dict | None]:
    """The newest head rows as a delta after the window's first row, plus optional state delta.

    Never raises: a delta is an optimization, and without one the client
    reads the rows over HTTP.
    """
    started = monotonic()
    try:
        workspace = await asyncio.wait_for(
            build_storage_v2_workspace(
                session_id=session_id,
                owner_id=owner_id,
                branch_mode="head",
                limit=PROJECTION_DELTA_WINDOW,
                anchor="tail",
                detail="lite",
            ),
            timeout=PROJECTION_DELTA_TIMEOUT_SECONDS,
        )
        return (
            _projection_delta_from_workspace(workspace),
            _state_delta_from_workspace(workspace) if include_state else None,
        )
    except Exception:  # noqa: BLE001 - see docstring
        logger.info(
            "workspace stream projection delta unavailable session=%s took_ms=%.0f",
            session_id,
            (monotonic() - started) * 1000,
            exc_info=True,
        )
        return None, None


async def _workspace_state_delta(session_id: UUID, owner_id: int) -> dict | None:
    """Header-only session state delta pushed inline on non-preview wakes."""
    started = monotonic()
    try:
        workspace = await asyncio.wait_for(
            build_storage_v2_workspace(
                session_id=session_id,
                owner_id=owner_id,
                branch_mode="head",
                limit=0,
                anchor="tail",
                include_projection=False,
            ),
            timeout=PROJECTION_DELTA_TIMEOUT_SECONDS,
        )
        return _state_delta_from_workspace(workspace)
    except Exception:  # noqa: BLE001 - see docstring
        logger.info(
            "workspace stream state delta unavailable session=%s took_ms=%.0f",
            session_id,
            (monotonic() - started) * 1000,
            exc_info=True,
        )
        return None


def _state_delta_from_workspace(workspace: object) -> dict | None:
    if not isinstance(workspace, dict):
        return None
    session_payload = workspace.get("session")
    if not isinstance(session_payload, dict):
        return None
    return {
        "session": session_payload,
        "transcript_revision": workspace.get("transcript_revision"),
        "workspace_revision": workspace.get("workspace_revision"),
    }


def _projection_delta_from_workspace(workspace: object) -> dict | None:
    projection = workspace.get("projection") if isinstance(workspace, dict) else None
    if not isinstance(projection, dict) or not projection.get("generation_id"):
        return None
    items = projection.get("items")
    if not isinstance(items, list):
        return None
    anchor_index = next(
        (
            index
            for index, item in enumerate(items)
            if isinstance(item, dict) and isinstance(item.get("event"), dict) and item["event"].get("cursor")
        ),
        None,
    )
    if anchor_index is None:
        return None
    delta = {
        **projection,
        "anchor_cursor": items[anchor_index]["event"]["cursor"],
        "items": items[anchor_index + 1 :],
        # A delta continues the held tail: nothing newer is left out of it.
        "has_more": False,
        "next_cursor": None,
    }
    if len(json.dumps(delta, default=str)) > PROJECTION_DELTA_MAX_BYTES:
        return None
    return delta


# A materialized commit's change set (transcript-replica.md, contract 5), published
# by the materializer on the session topic. Its fields are flat on the payload.
TRANSCRIPT_CHANGES_KIND = "transcript_changes"
_TRANSCRIPT_CHANGE_FIELDS = ("session_id", "base_revision", "revision", "rows", "reset")


def _transcript_change_set(payload: dict | None, owner_id: int | None) -> dict | None:
    """The SSE data of a ``transcript_changes`` message: the change set as published, its URLs signed for this reader."""
    if not isinstance(payload, dict) or type(payload.get("revision")) is not int or type(payload.get("base_revision")) is not int:
        return None
    change = {name: payload[name] for name in _TRANSCRIPT_CHANGE_FIELDS if name in payload}
    change["rows"] = (
        transcript_reads.signed_change_rows(change.get("rows") or [], owner_id=owner_id) if owner_id else change.get("rows") or []
    )
    change["reset"] = payload.get("reset") is True
    return change


async def _live_catalog_workspace_stream(
    request: Request,
    *,
    session_id: UUID,
    skip_initial: bool,
    known_workspace_fingerprint: str | None = None,
    owner_id: int | None = None,
    last_event_id: int | None = None,
    stream_epoch: str | None = None,
    include_canary_markers: bool = False,
    heartbeat_interval_seconds: float | None = None,
    accepted_preview_kinds: frozenset[str] = frozenset(),
    projection_delta: bool = False,
    include_state: bool = False,
    transcript_revision: int | None = None,
    wake_rows: bool = False,
    transcript_changes: bool = False,
    materialized_revision: int | None = None,
):
    """Live-only invalidation stream; archive detail is fetched via a child.

    The storage-v2 workspace fingerprint is not the same coordinate as the
    live-catalog commit sequence, so it cannot safely authorize skipping the
    first invalidation here. A reconnect with a Last-Event-ID can use replay;
    a fresh attachment takes the conservative initial-fetch path.

    The pubsub topic is keyed on session id alone and the frames carry live
    transcript previews, so the caller must verify session ownership before
    entering this generator; ``owner_id`` here is only a commit-seq hint.
    """

    from zerg.services.session_pubsub import TOPIC_HOST_LIFECYCLE
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import topic_session

    bus = get_pubsub()
    topic = topic_session(str(session_id))
    current_stream_epoch = bus.stream_epoch
    lifecycle_sequence = bus.peek_latest_seq(TOPIC_HOST_LIFECYCLE)
    from zerg.services.runtime_admission import runtime_admission

    runtime = runtime_admission()
    yield {
        "event": "connected",
        "data": json.dumps(
            {
                "session_id": str(session_id),
                "stream_epoch": current_stream_epoch,
                "server_now_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
                "runtime_epoch": runtime.runtime_epoch,
                "admission": runtime.admission,
                "transcript_revision": transcript_revision,
                **({"materialized_revision": materialized_revision} if transcript_changes else {}),
            }
        ),
    }
    yield {"event": "host_lifecycle", "data": json.dumps(runtime.host_lifecycle())}
    replay_gap = bus.replay_gap(topic, since_seq=last_event_id, stream_epoch=stream_epoch)
    subscribe_since_seq = None if replay_gap else last_event_id
    subscribed_at = monotonic()
    with (
        bus.subscribe(topic, since_seq=subscribe_since_seq) as subscription,
        bus.subscribe(TOPIC_HOST_LIFECYCLE, since_seq=lifecycle_sequence) as lifecycle_subscription,
    ):
        if skip_initial and (last_event_id is None or replay_gap):
            # Keep the snapshot-to-stream handoff safe until both surfaces use
            # one comparable live workspace coordinate. The fingerprint is
            # intentionally accepted by this path for contract symmetry, but
            # it is not comparable to the live catalog commit yet. A replay
            # that cannot be served (a restart, a wrapped ring) is a fresh
            # attachment too: send the frame that says where things are.
            skip_initial = False
        if replay_gap:
            yield {
                "event": "replay_gap",
                "id": str(replay_gap.latest_seq) if replay_gap.latest_seq else None,
                "data": json.dumps(
                    {
                        "session_id": str(session_id),
                        "requested_seq": replay_gap.requested_seq,
                        "earliest_seq": replay_gap.earliest_seq,
                        "latest_seq": replay_gap.latest_seq,
                        "reason": replay_gap.reason,
                        "stream_epoch": replay_gap.stream_epoch or current_stream_epoch,
                    }
                ),
            }
        if not skip_initial:
            yield {
                "event": "workspace_changed",
                "data": json.dumps(
                    {
                        "session_id": str(session_id),
                        "stream_epoch": current_stream_epoch,
                        "latest_event_id": 0,
                        "server_now_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
                        "pubsub_seq": 0,
                        "transcript_revision": transcript_revision,
                    }
                ),
            }
        if last_event_id is None or replay_gap:
            # A page that opens a session mid-turn is shown the turn so far: the
            # newest frame of each live item, oldest first. These carry no id, so
            # the resume cursor stays where the topic is; the page drops each
            # item once its saved row is drawn.
            for item in bus.live_turns.replay(str(session_id)):
                preview = _workspace_transcript_preview_from_payload({"transcript_preview": item})
                if preview is None:
                    continue
                if preview.get("kind") not in (None, "reply", "tool", "subagent") and preview.get("kind") not in accepted_preview_kinds:
                    continue
                yield {
                    "event": "workspace_changed",
                    "data": json.dumps(
                        {
                            "session_id": str(session_id),
                            "stream_epoch": current_stream_epoch,
                            "change_kind": "transcript_preview",
                            "latest_event_id": 0,
                            "server_now_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
                            "replayed": True,
                            "transcript_preview": preview,
                        },
                        default=str,
                    ),
                }
        last_heartbeat = monotonic()
        # One projection read at a time; an ingest that lands during it asks
        # for one more read when it finishes, which covers both.
        # Each pushed delta names the newest ingest wake read before it began,
        # so the client keeps waiting for one that covers a later wake.
        delta_task: asyncio.Task | None = None
        delta_task_seq = 0
        delta_rerun = False
        delta_seq = 0
        # Earliest publish behind the running delta read, and behind the rerun it owes.
        delta_published = None
        delta_rerun_published = None
        state_task: asyncio.Task | None = None
        state_task_seq = 0
        state_rerun = False
        state_seq = 0
        state_published = None
        state_rerun_published = None
        push_stream = "canary" if include_canary_markers else "workspace"
        try:
            while not await request.is_disconnected():
                if delta_task is not None and delta_task.done():
                    delta, piggybacked_state = delta_task.result()
                    delta_task = None
                    now_ms = int(datetime.now(timezone.utc).timestamp() * 1000)
                    if piggybacked_state is not None:
                        yield {
                            "event": "state_delta",
                            "data": json.dumps(
                                {
                                    "session_id": str(session_id),
                                    "pubsub_seq": delta_task_seq,
                                    "server_now_ms": now_ms,
                                    "state": piggybacked_state,
                                },
                                default=str,
                            ),
                        }
                        observe_push(f"{push_stream}_state_delta", delta_published, session_id=str(session_id), subscribed_at=subscribed_at)
                    if delta is not None:
                        yield {
                            "event": "projection_delta",
                            "data": json.dumps(
                                {
                                    "session_id": str(session_id),
                                    "pubsub_seq": delta_task_seq,
                                    "server_now_ms": now_ms,
                                    "delta": delta,
                                },
                                default=str,
                            ),
                        }
                        observe_push(f"{push_stream}_delta", delta_published, session_id=str(session_id), subscribed_at=subscribed_at)
                    delta_published = None
                    if delta_rerun and owner_id is not None:
                        delta_rerun = False
                        delta_task_seq = delta_seq
                        delta_published, delta_rerun_published = delta_rerun_published, None
                        delta_task = asyncio.create_task(_workspace_projection_delta(session_id, owner_id, include_state=include_state))
                if state_task is not None and state_task.done():
                    state_delta = state_task.result()
                    state_task = None
                    if state_delta is not None:
                        yield {
                            "event": "state_delta",
                            "data": json.dumps(
                                {
                                    "session_id": str(session_id),
                                    "pubsub_seq": state_task_seq,
                                    "server_now_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
                                    "state": state_delta,
                                },
                                default=str,
                            ),
                        }
                        observe_push(f"{push_stream}_state_delta", state_published, session_id=str(session_id), subscribed_at=subscribed_at)
                    state_published = None
                    if state_rerun and owner_id is not None:
                        state_rerun = False
                        state_task_seq = state_seq
                        state_published, state_rerun_published = state_rerun_published, None
                        state_task = asyncio.create_task(_workspace_state_delta(session_id, owner_id))
                message, lifecycle_message = await _wait_for_workspace_stream_messages(
                    subscription, lifecycle_subscription, delta_task, state_task
                )
                if subscription.take_overflow() or lifecycle_subscription.take_overflow():
                    # A lost wake cannot be re-derived here. End the response:
                    # the client reconnects with its Last-Event-ID and either
                    # replays from the topic buffer or gets a replay_gap and
                    # reconciles from durable state.
                    logger.info("workspace stream overflowed session=%s; ending response for resume", session_id)
                    return
                if lifecycle_message is not None and lifecycle_message.payload.get("kind") == "runtime_lifecycle":
                    lifecycle = lifecycle_message.payload.get("host_lifecycle")
                    if isinstance(lifecycle, dict):
                        yield {"event": "host_lifecycle", "data": json.dumps(lifecycle)}
                    if lifecycle_message.payload.get("drain_complete"):
                        return
                if (
                    message is None
                    and lifecycle_message is None
                    and ((delta_task is not None and delta_task.done()) or (state_task is not None and state_task.done()))
                ):
                    continue  # a delta read finished; the loop top sends it
                if message is None:
                    if heartbeat_interval_seconds is None or monotonic() - last_heartbeat >= heartbeat_interval_seconds:
                        yield {"event": "heartbeat", "data": json.dumps({"timestamp": _utc_now_z()})}
                        last_heartbeat = monotonic()
                    continue
                # A burst of wakes shares one commit lookup. Each wake still
                # gets its own frame (its seq is the resume cursor), but a
                # lookup made after the last of them was published is a valid
                # lower bound for all of them, so the frames behind the first
                # no longer each wait for a catalog read of their own.
                burst_lookup: tuple[int | None, int | None] | None = None
                burst_messages = [message, *subscription.drain_nowait_messages()]
                for message in burst_messages:
                    if _workspace_change_kind(message.payload) == TRANSCRIPT_CHANGES_KIND:
                        # Only a connection that asked for change sets hears of
                        # one; to every other one the message does not exist.
                        change = _transcript_change_set(message.payload, owner_id) if transcript_changes else None
                        if change is not None:
                            yield {"event": "transcript_changes", "id": str(message.seq), "data": json.dumps(change, default=str)}
                            observe_push(
                                f"{push_stream}_transcript_changes",
                                earliest_publish([message]),
                                session_id=str(session_id),
                                subscribed_at=subscribed_at,
                            )
                        continue
                    preview = _workspace_transcript_preview_from_payload(message.payload)
                    if isinstance(preview, dict) and preview.get("kind") not in (None, "reply", "tool", "subagent"):
                        if preview.get("kind") not in accepted_preview_kinds:
                            # A client that did not ask for this kind (thinking) cannot tell it from the reply, so it gets no frame at all,
                            # not even a wake: the web tabs and the iOS build that predate kinds see exactly what they saw before.
                            continue
                    preview_event_id = _workspace_preview_event_id(preview)
                    latest_event_id = -abs(preview_event_id) if preview_event_id is not None else 0
                    catalog_commit_seq = _workspace_catalog_commit_seq(message.payload)
                    # An ingest wake names the revision its own commit gave the transcript.
                    frame_transcript_revision: int | None = _workspace_transcript_revision(message.payload)
                    # A live preview wake is provisional text that arrives before its durable write; it has no commit of its
                    # own. Looking up the current commit would only attach an unrelated one, and the lookup is a catalog read
                    # in a worker thread behind every other read on the host: on a busy host each preview frame waited for it
                    # and the live reply reached the client seconds late, in a burst.
                    if (
                        catalog_commit_seq is None
                        and owner_id is not None
                        and _workspace_change_kind(message.payload) != "transcript_preview"
                    ):
                        if burst_lookup is None:
                            burst_lookup = await _workspace_commit_lookup(session_id, owner_id)
                        catalog_commit_seq, frame_transcript_revision = burst_lookup
                    change_kind = _workspace_change_kind(message.payload)
                    # The commit's rows, encoded once at ingest for every viewer (zerg.services.wake_rows).
                    rows_json = _workspace_wake_rows(message.payload) if wake_rows and change_kind == "ingest" else None
                    rows_skipped = (
                        None
                        if rows_json is not None or not wake_rows or change_kind != "ingest"
                        else _workspace_rows_skipped(message.payload)
                    )
                    delta_follows = projection_delta and owner_id is not None and change_kind == "ingest" and rows_json is None
                    state_follows = include_state and owner_id is not None and change_kind != "transcript_preview"
                    if delta_follows:
                        delta_seq = message.seq
                        if delta_task is None:
                            delta_task_seq = delta_seq
                            delta_published = earliest_publish([message])
                            delta_task = asyncio.create_task(_workspace_projection_delta(session_id, owner_id, include_state=include_state))
                        else:
                            delta_rerun = True
                            delta_rerun_published = earliest_publish([message], delta_rerun_published)
                    elif state_follows:
                        state_seq = message.seq
                        if state_task is None:
                            state_task_seq = state_seq
                            state_published = earliest_publish([message])
                            state_task = asyncio.create_task(_workspace_state_delta(session_id, owner_id))
                        else:
                            state_rerun = True
                            state_rerun_published = earliest_publish([message], state_rerun_published)
                    published = earliest_publish([message])
                    # A wake published before this stream subscribed is a replay from the topic
                    # buffer on reconnect (a phone back from the background): its fanout stamp says
                    # how long the client was away, so clients must not time it as a live change.
                    replayed = published is not None and published[0] < subscribed_at
                    yield {
                        "event": "workspace_changed",
                        "id": str(message.seq),
                        "data": _with_wake_rows(
                            json.dumps(
                                {
                                    "session_id": str(session_id),
                                    "stream_epoch": current_stream_epoch,
                                    "change_kind": change_kind,
                                    **({"projection_delta": "follows"} if delta_follows else {}),
                                    **({"state_delta": "follows"} if state_follows else {}),
                                    "latest_event_id": latest_event_id,
                                    "server_now_ms": int(datetime.now(timezone.utc).timestamp() * 1000),
                                    "catalog_commit_seq": catalog_commit_seq,
                                    "server_fanout_at_ms": _workspace_server_fanout_at_ms(message.payload),
                                    "pubsub_seq": message.seq,
                                    **({"replayed": True} if replayed else {}),
                                    # Ingest timing the browser echoes back on paint (zerg/speed/transcript_latency.py).
                                    **({"trace": message.payload["trace"]} if isinstance(message.payload.get("trace"), dict) else {}),
                                    **(_canary_workspace_marker_fields(message.payload) if include_canary_markers else {}),
                                    "transcript_preview": preview,
                                    **({"transcript_revision": frame_transcript_revision} if frame_transcript_revision is not None else {}),
                                    **({"rows_skipped": rows_skipped} if rows_skipped else {}),
                                }
                            ),
                            rows_json,
                        ),
                    }
                    observe_push(push_stream, published, session_id=str(session_id), subscribed_at=subscribed_at)
        finally:
            if delta_task is not None:
                delta_task.cancel()
            if state_task is not None:
                state_task.cancel()


@timeline_stream_router.get("/sessions/{session_id}/workspace/stream")
async def stream_session_workspace(
    request: Request,
    session_id: UUID,
    skip_initial: bool = Query(
        False,
        description="When true, wait for first change before emitting workspace_changed.",
    ),
    known_workspace_fingerprint: str | None = Query(
        None,
        description="Fingerprint from the client's rendered workspace snapshot; when stale, skip_initial is ignored.",
    ),
    stream_epoch: str | None = Query(
        None,
        max_length=128,
        description="Process epoch paired with Last-Event-ID; mismatches force durable snapshot reconciliation.",
    ),
    preview_kinds: str | None = Query(
        None,
        max_length=64,
        description=(
            "Comma-separated preview kinds the client can render beyond reply, tool and subagent. `thinking` sends reasoning text on "
            "transcript_preview frames; without it a thinking preview is never sent to this connection."
        ),
    ),
    projection_delta: bool = Query(
        False,
        description=(
            "When true, an ingest wake is marked `projection_delta: follows` and the newest head rows (lite detail) arrive "
            "in a following `projection_delta` frame, so the client need not read them back over HTTP."
        ),
    ),
    include_state: bool = Query(
        False,
        description=(
            "When true, non-preview wakes are marked `state_delta: follows` and the updated session header/state arrives "
            "in a following `state_delta` frame, avoiding an HTTP workspace refetch on runtime updates."
        ),
    ),
    wake_rows: bool = Query(
        False,
        description=(
            "When true, an ingest wake whose commit only appended rows carries them as `rows` (lite detail, with "
            "`base_revision`, the revision they follow, and `tool_states` for held calls they finish); any other ingest "
            "wake says why in `rows_skipped`. Such a wake sends no `projection_delta`."
        ),
    ),
    transcript_changes: bool = Query(
        False,
        description=(
            "When true, each materialized commit arrives as a `transcript_changes` frame carrying its change set "
            "(session_id, base_revision, revision, rows, reset; transcript-replica.md), and the `connected` frame names "
            "the session's `materialized_revision`. Without it no such frame is sent."
        ),
    ),
    caller: Caller = Depends(get_current_browser_caller_short_lived),
) -> EventSourceResponse:
    """SSE stream that emits workspace_changed when the session's data mutates.

    The browser subscribes on session detail page load and uses each event to
    invalidate React Query caches — replacing the 5-second polling interval
    with event-driven refresh.
    """
    # SSE Last-Event-ID for replay on reconnect. Header is canonical; ignore
    # malformed values rather than 400ing the reconnect.
    last_event_id: int | None = None
    raw = request.headers.get("Last-Event-ID")
    if raw:
        try:
            last_event_id = max(0, int(raw))
        except ValueError:
            last_event_id = None

    # The pubsub topic is keyed on session id alone, so subscribing is not
    # an authorization decision. Resolve the session through the canonical
    # owner-scoped read first and fail closed: a session the caller cannot
    # open on detail must not stream its live transcript preview here.
    try:
        owned_session, _provider_alias, _commit_seq = await asyncio.to_thread(
            read_live_catalog_session,
            session_id,
            owner_id=caller.owner_id,
        )
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    if owned_session is None:
        raise HTTPException(status_code=404, detail=f"Session {session_id} not found")
    return EventSourceResponse(
        _live_catalog_workspace_stream(
            request,
            session_id=session_id,
            skip_initial=skip_initial,
            last_event_id=last_event_id,
            known_workspace_fingerprint=known_workspace_fingerprint,
            owner_id=caller.owner_id,
            stream_epoch=stream_epoch,
            accepted_preview_kinds=frozenset(k.strip() for k in (preview_kinds or "").split(",") if k.strip()),
            projection_delta=projection_delta,
            include_state=include_state,
            transcript_revision=transcript_revision_of(owned_session),
            wake_rows=wake_rows,
            transcript_changes=transcript_changes,
            materialized_revision=(
                await transcript_reads.materialized_revision(session_id, owner_id=int(caller.owner_id)) if transcript_changes else None
            ),
        )
    )
