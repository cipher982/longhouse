"""Mint the read-only machine-summary token (``auth/machine_summary_token``).

`POST /api/internal/machine-summary-token` authenticates with this tenant's own
`X-Internal-Token` (the internal secret the operating control plane gave it), so
an operator with control-plane access can mint one with no browser sign-in. The
token can only read `GET /api/agents/machines/summary`, so no step-up applies.
"""

from __future__ import annotations

import hmac

from fastapi import APIRouter
from fastapi import Header
from fastapi import HTTPException
from fastapi import Query

from zerg.auth.machine_summary_token import MACHINE_SUMMARY_SCOPE
from zerg.auth.machine_summary_token import issue_machine_summary_token
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.config import get_settings
from zerg.services.catalogd_supervisor import get_catalogd_client

router = APIRouter(prefix="/internal", tags=["internal-machine-summary-token"])


@router.post("/machine-summary-token", include_in_schema=False)
async def mint_machine_summary_token(
    days: int = Query(180, ge=1, le=365), x_internal_token: str | None = Header(None, alias="X-Internal-Token")
) -> dict:
    expected = str(get_settings().internal_api_secret or "")
    if not x_internal_token or not expected or not hmac.compare_digest(x_internal_token.encode(), expected.encode()):
        raise HTTPException(status_code=401, detail="internal authentication required")
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise HTTPException(status_code=503, detail="catalog unavailable")
    try:
        owner = await catalogd.call("auth.owner.get.v2", {})
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise HTTPException(status_code=503, detail="catalog unavailable") from exc
    if owner.get("found") is not True:
        raise HTTPException(status_code=404, detail="no owner")
    token, expires_at = issue_machine_summary_token(owner_id=int(owner["owner_id"]), lifetime_seconds=days * 86400)
    return {"token": token, "scope": MACHINE_SUMMARY_SCOPE, "expires_at": expires_at}
