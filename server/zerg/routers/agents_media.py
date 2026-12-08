"""Browser media reads, served from the storage-v2 media store."""

from __future__ import annotations

from fastapi import APIRouter
from fastapi import Depends
from fastapi import Response

from zerg.auth.caller import Caller
from zerg.dependencies.browser_route_auth import get_media_route_caller
from zerg.routers.agents_storage_v2 import media_blob_response
from zerg.routers.agents_storage_v2 import read_storage_v2_media_bytes
from zerg.routers.agents_storage_v2 import read_storage_v2_media_manifest

# The machine surface for media is /api/agents/storage/v2/media/* only. The
# legacy /api/agents/media claims, upload and read routes were removed: they
# stored blobs outside storage admission and the tenant byte ceiling, and no
# released engine calls them (the engine refuses any media path but storage v2).
browser_router = APIRouter(prefix="/media", tags=["media"])


@browser_router.get("/{sha256}/blob")
async def get_browser_media_blob(
    sha256: str,
    current_user: Caller = Depends(get_media_route_caller),
) -> Response:
    """Fetch a browser-visible media blob by hash.

    The bytes come from the storage-v2 media store, which owns the live table
    and verifies each object on read. The legacy agents models are not consulted:
    their columns are not the ones the catalog writes, so they could never
    resolve a hash the engine uploaded.
    """

    canonical_hash, media, data = await read_storage_v2_media_bytes(
        sha256,
        owner_id=current_user.owner_id,
    )
    return media_blob_response(canonical_hash, media["mime_type"], len(data), data)


@browser_router.head("/{sha256}")
async def head_browser_media_blob(
    sha256: str,
    current_user: Caller = Depends(get_media_route_caller),
) -> Response:
    """Cheap browser integrity probe for a visible media blob."""

    canonical_hash, media = await read_storage_v2_media_manifest(
        sha256,
        owner_id=current_user.owner_id,
    )
    return media_blob_response(canonical_hash, media["mime_type"], int(media["byte_size"]))
