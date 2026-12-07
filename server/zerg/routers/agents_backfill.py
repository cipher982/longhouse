"""Agents API — ingest health over the canonical catalog facts."""

from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import status

from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.dependencies.agents_auth import owner_id_from_caller
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.agents_auth import verify_agents_caller
from zerg.models.device_token import DeviceToken
from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.fidelity_canary import canary as fidelity_canary
from zerg.services.session_views import IngestHealthResponse
from zerg.services.shape_canary import available as shape_canary_available
from zerg.services.shape_canary import canary as shape_canary

router = APIRouter(prefix="/agents", tags=["agents"])


@router.get("/ingest-health", response_model=IngestHealthResponse)
async def get_ingest_health(
    _auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> IngestHealthResponse:
    """Check ingest freshness -- detects if sessions have stopped shipping."""
    from zerg.services.ingest_health import compute_ingest_health_from_catalog_facts

    owner_id = owner_id_from_caller(_auth)
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={"code": "catalog_unavailable", "message": "Catalog health is temporarily unavailable."},
        )
    try:
        facts = await catalogd.call("storage.health.v2", {"owner_id": str(owner_id)})
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail={"code": "catalog_unavailable", "message": "Catalog health is temporarily unavailable."},
        ) from exc
    health = compute_ingest_health_from_catalog_facts(facts)
    health["shape_canary"] = "on" if shape_canary_available() else "unavailable"
    health["unrecognized_shapes"] = shape_canary.snapshot()
    canary_stats = fidelity_canary.stats()
    health["fidelity_anomalies"] = fidelity_canary.snapshot()
    health["fidelity_canary_observed"] = canary_stats["observed"]
    health["fidelity_canary_overflowed"] = canary_stats["overflowed"]
    return IngestHealthResponse(**health)
