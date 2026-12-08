"""Browser-owned data deletion routes.

The Privacy and Security pages promise a user can export their data and delete
a session, their whole history, or their account. These are the endpoints behind
that promise. Deletion is immediate: no soft delete, no grace period, no
recovery. Export builds a zip in the background that only the owner can download
and that expires.

``complete`` and ``partial`` are part of the contract, not decoration. A 200
here means the deletion ran, not that everything is gone; when a store could not
be reached owner-scoped, ``complete`` is false and ``partial`` names what
survived. Callers that render this as "deleted" without reading those two fields
are telling the user something the server did not say. ``tiers`` gives one row
per store (live catalog, search, object store, media, archive database, archive
files, backups) so a client can show where a deletion stands.
"""

from __future__ import annotations

import logging
from dataclasses import asdict
from uuid import UUID

from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import Request
from fastapi import status
from fastapi.responses import FileResponse
from pydantic import Field

from zerg.auth.device_scope import refuse_device_credential
from zerg.auth.recent_login import require_recent_login
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.auth import _auth_compat_db
from zerg.dependencies.auth import get_current_user
from zerg.dependencies.browser_auth import get_current_browser_caller
from zerg.dependencies.rate_limit import limit_per_account
from zerg.routers.agents_storage_v2 import admit_storage_write
from zerg.routers.device_tokens import revoke_all_owner_tokens
from zerg.services import data_export
from zerg.services.account_closure import request_workspace_removal
from zerg.services.data_deletion import DataDeletionUnavailable
from zerg.services.data_deletion import SessionNotFound
from zerg.services.data_deletion import delete_account_data
from zerg.services.data_deletion import delete_session_data
from zerg.utils.time import UTCBaseModel

logger = logging.getLogger(__name__)

router = APIRouter(
    prefix="/user-data",
    tags=["user-data"],
    dependencies=[Depends(get_current_browser_caller), Depends(require_single_tenant)],
)


def _recent_login(action: str):
    """Require a sign-in from the last 10 minutes.

    The browser-caller dependency resolves the cookie without recording when
    the person signed in. ``get_current_user`` is the strategy path that stamps
    ``auth_time``; without it ``require_recent_login`` would see no stamp and
    let a refreshed or stolen session through.
    """

    def dependency(request: Request, _user=Depends(get_current_user)) -> None:
        require_recent_login(request, action=action)

    return dependency


_COMPLETE_DESCRIPTION = "True only when nothing was left behind. When false, `partial` names every store that still holds data."
_PARTIAL_DESCRIPTION = "Human-readable statements of what was NOT deleted. Empty only when `complete` is true."


class TierStatusResponse(UTCBaseModel):
    name: str = Field(
        ..., description="live_catalog, search_index, object_store, media_objects, archive_database, archive_files or backups"
    )
    state: str = Field(..., description="deleted, nothing_there, incomplete, or ages_out (backups only)")
    detail: str = ""


class SessionDeletionResponse(UTCBaseModel):
    session_id: str
    already_deleted: bool
    complete: bool = Field(..., description=_COMPLETE_DESCRIPTION)
    partial: list[str] = Field(..., description=_PARTIAL_DESCRIPTION)
    raw_objects_deleted: int
    render_objects_deleted: int
    media_objects_deleted: int
    media_objects_retained_shared: int
    object_bytes_deleted: int
    manifest_rows_retired: int
    live_rows_removed: int
    search_index_removed: bool
    archive_rows_deleted: int
    archive_files_removed: int
    tiers: list[TierStatusResponse]


class AccountDeletionRequest(UTCBaseModel):
    confirm: bool = Field(..., description="Must be true. Account data deletion is immediate and irreversible.")
    confirmation: str = Field(..., description="The account email, typed by the person. Must match the signed-in account.")


class AccountDeletionResponse(UTCBaseModel):
    owner_id: int
    sessions_deleted: int
    complete: bool = Field(..., description=_COMPLETE_DESCRIPTION)
    partial: list[str] = Field(..., description=_PARTIAL_DESCRIPTION)
    raw_objects_deleted: int
    render_objects_deleted: int
    media_objects_deleted: int
    media_objects_retained_shared: int
    object_bytes_deleted: int
    manifest_rows_retired: int
    live_rows_removed: int
    search_indexes_removed: int
    archive_rows_deleted: int
    archive_files_removed: int
    tiers: list[TierStatusResponse]
    exports_removed: int
    device_tokens_revoked: int
    workspace_removal: str = Field(..., description="requested, not_applicable, or failed")
    workspace_removal_detail: str


@router.delete(
    "/sessions/{session_id}",
    response_model=SessionDeletionResponse,
    dependencies=[Depends(limit_per_account("session-delete", limit=120, window_seconds=60))],
)
async def delete_user_session(
    session_id: UUID,
    current_user=Depends(get_current_browser_caller),
) -> SessionDeletionResponse:
    """Delete one of the caller's sessions from every store.

    A caller who cannot prove ownership gets 404 whether the session never
    existed or belongs to someone else. Distinguishing those would turn a
    guessed UUID into an existence oracle. A session the caller owns that was
    already deleted answers 200 with ``already_deleted`` true, so a retry after
    a partial failure finishes the job instead of failing.

    Existing export archives are removed too: each is a full copy of the
    caller's transcripts, including this session.
    """
    try:
        report = await delete_session_data(session_id=session_id, owner_id=int(current_user.id))
    except SessionNotFound as exc:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail=f"Session {session_id} not found") from exc
    except DataDeletionUnavailable as exc:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail=str(exc)) from exc
    try:
        data_export.delete_all_exports(int(current_user.id))
    except data_export.ExportError as exc:
        report.partial.append(str(exc))
        report.complete = False
    if not report.complete:
        logger.warning(
            "Session deletion left data behind session=%s owner=%s remaining=%s",
            report.session_id,
            current_user.id,
            "; ".join(report.partial),
        )
    return SessionDeletionResponse(**asdict(report))


@router.delete(
    "/account",
    response_model=AccountDeletionResponse,
    dependencies=[
        Depends(_recent_login("delete your account")),
        Depends(limit_per_account("account-delete", limit=5, window_seconds=600)),
    ],
)
async def delete_user_account_data(
    body: AccountDeletionRequest,
    current_user=Depends(get_current_browser_caller),
    db=Depends(_auth_compat_db),
) -> AccountDeletionResponse:
    """Delete everything the caller has, then ask for the hosted workspace to be removed.

    Needs a sign-in from the last 10 minutes (``reauth_required``), and the
    account email typed exactly. Every store is purged before the control plane
    is asked to remove the workspace, so a slow or failed removal never leaves
    transcripts behind; retrying after a failure is safe.
    """
    refuse_device_credential(current_user, action="delete the account")
    if not body.confirm:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="confirm must be true to delete your account data",
        )
    email = str(getattr(current_user, "email", "") or "").strip().casefold()
    if not email or body.confirmation.strip().casefold() != email:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="Type your account email exactly to confirm.",
        )
    owner_id = int(current_user.id)
    # Cut off every machine first: one still shipping would put transcripts
    # back while this runs, and nothing could tell the person it had.
    tokens_revoked = await revoke_all_owner_tokens(owner_id=owner_id, db=db)
    try:
        report = await delete_account_data(owner_id=owner_id)
    except DataDeletionUnavailable as exc:
        raise HTTPException(status_code=status.HTTP_503_SERVICE_UNAVAILABLE, detail=str(exc)) from exc
    exports_removed = 0
    try:
        exports_removed = data_export.delete_all_exports(owner_id)
    except data_export.ExportError as exc:
        report.partial.append(str(exc))
        report.complete = False
    removal = None
    if report.complete:
        # Only a fully purged workspace is handed back for removal. If a store
        # failed, the person retries and the removal waits for that.
        removal = await request_workspace_removal()
    if not report.complete:
        logger.warning(
            "Account deletion left data behind owner=%s sessions=%d remaining=%s",
            report.owner_id,
            report.sessions_deleted,
            "; ".join(report.partial),
        )
    payload = asdict(report)
    return AccountDeletionResponse(
        **payload,
        exports_removed=exports_removed,
        device_tokens_revoked=tokens_revoked,
        workspace_removal=removal.state if removal else "failed",
        workspace_removal_detail=removal.detail if removal else "Not requested: some data is still in place. Retry the deletion.",
    )


class ExportStatusResponse(UTCBaseModel):
    export_id: str
    state: str = Field(..., description="queued, running, ready, failed or expired")
    created_at: str
    sessions_total: int
    sessions_done: int
    files_written: int
    bytes_written: int
    finished_at: str | None = None
    expires_at: str | None = None
    zip_bytes: int | None = None
    error: str | None = None
    download_url: str | None = Field(None, description="Present only while the archive is ready and unexpired. Owner-only.")


def _export_response(item: data_export.ExportStatus) -> ExportStatusResponse:
    return ExportStatusResponse(
        export_id=item.export_id,
        state=item.state,
        created_at=item.created_at,
        sessions_total=item.sessions_total,
        sessions_done=item.sessions_done,
        files_written=item.files_written,
        bytes_written=item.bytes_written,
        finished_at=item.finished_at,
        expires_at=item.expires_at,
        zip_bytes=item.zip_bytes,
        error=item.error,
        download_url=f"/api/user-data/exports/{item.export_id}/download" if item.state == "ready" else None,
    )


@router.post(
    "/exports",
    response_model=ExportStatusResponse,
    status_code=status.HTTP_202_ACCEPTED,
    dependencies=[
        Depends(_recent_login("export your data")),
        Depends(limit_per_account("export-start", limit=5, window_seconds=3600)),
    ],
)
async def start_user_export(current_user=Depends(get_current_browser_caller)) -> ExportStatusResponse:
    """Start building a zip of everything the caller has. One runs at a time.

    A full copy of every transcript is a credential-grade secret, so this needs
    a recent sign-in like minting a device token does.
    """
    refuse_device_credential(current_user, action="export data")
    # An export copies every transcript to disk. It is never refused for the
    # stored-byte ceiling (a user at their limit may want their data out), only
    # when the disk itself is nearly full.
    await admit_storage_write(admitted_bytes=0, path="data_export", enforce_stored_ceiling=False)
    return _export_response(data_export.start_export(int(current_user.id)))


@router.get("/exports", response_model=list[ExportStatusResponse])
async def list_user_exports(current_user=Depends(get_current_browser_caller)) -> list[ExportStatusResponse]:
    return [_export_response(item) for item in data_export.list_exports(int(current_user.id))]


@router.get("/exports/{export_id}", response_model=ExportStatusResponse)
async def get_user_export(export_id: str, current_user=Depends(get_current_browser_caller)) -> ExportStatusResponse:
    item = data_export.get_export(int(current_user.id), export_id)
    if item is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Export not found")
    return _export_response(item)


@router.get(
    "/exports/{export_id}/download",
    dependencies=[Depends(limit_per_account("export-download", limit=20, window_seconds=600))],
)
async def download_user_export(export_id: str, current_user=Depends(get_current_browser_caller)) -> FileResponse:
    """The finished zip. Owner-only; gone once it expires (24 hours after it is ready)."""
    refuse_device_credential(current_user, action="download an export")
    path = data_export.export_file(int(current_user.id), export_id)
    if path is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Export not found, not ready, or expired")
    return FileResponse(path, media_type="application/zip", filename=path.name, headers={"Cache-Control": "no-store"})


@router.delete("/exports/{export_id}", status_code=status.HTTP_204_NO_CONTENT)
async def delete_user_export(export_id: str, current_user=Depends(get_current_browser_caller)) -> None:
    owner_id = int(current_user.id)
    if data_export.get_export(owner_id, export_id) is None:
        raise HTTPException(status_code=status.HTTP_404_NOT_FOUND, detail="Export not found")
    data_export.delete_export(owner_id, export_id)
