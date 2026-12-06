"""Ask the control plane to remove a hosted workspace after its data is purged.

A hosted tenant is one container and one SQLite directory. Deleting its data
inside the container is not the end of the account: the container, its data
directory and the Stripe subscription belong to the control plane, which erases
the directory and records ``data_erased_at`` when it has. A self-hosted install
has no control plane, so there is nothing to ask and ``not_applicable`` says so.
"""

from __future__ import annotations

import logging
import os
from dataclasses import dataclass

import httpx

from zerg.config import get_settings

logger = logging.getLogger(__name__)

CLOSE_TIMEOUT_SECONDS = 20.0


@dataclass(frozen=True)
class WorkspaceRemoval:
    # requested | not_applicable | failed
    state: str
    detail: str = ""


def hosted_tenant_id() -> str | None:
    """The tenant subdomain when this process runs as a hosted tenant, else None."""

    settings = get_settings()
    tenant = os.getenv("INSTANCE_ID", "").strip()
    if tenant and settings.control_plane_url and settings.internal_api_secret:
        return tenant
    return None


async def request_workspace_removal() -> WorkspaceRemoval:
    tenant = hosted_tenant_id()
    if tenant is None:
        return WorkspaceRemoval("not_applicable", "This is not a hosted workspace, so there is no hosted workspace to remove.")
    settings = get_settings()
    url = f"{str(settings.control_plane_url).rstrip('/')}/api/tenant/{tenant}/close-account"
    try:
        async with httpx.AsyncClient(timeout=CLOSE_TIMEOUT_SECONDS) as client:
            response = await client.post(url, headers={"X-Internal-Token": settings.internal_api_secret})
    except httpx.HTTPError as exc:
        logger.warning("workspace removal request failed: %s", exc)
        return WorkspaceRemoval("failed", f"Could not reach the control plane: {type(exc).__name__}")
    if response.status_code >= 300:
        logger.warning("workspace removal refused: %s %s", response.status_code, response.text[:200])
        return WorkspaceRemoval("failed", f"The control plane answered {response.status_code}")
    return WorkspaceRemoval("requested", "The control plane is removing this workspace and its data directory.")


__all__ = ["WorkspaceRemoval", "hosted_tenant_id", "request_workspace_removal"]
