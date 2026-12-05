"""/metrics endpoint that exposes Prometheus counters in text-format."""

from __future__ import annotations

import hmac
import logging
import os
import time

from fastapi import APIRouter
from fastapi import HTTPException
from fastapi import Request
from fastapi import Response
from fastapi import status

from zerg.config import get_settings
from zerg.middleware.host_guard import is_direct_loopback_request

# The import might fail in extremely minimal test environments where the
# optional dependency was skipped.  In that case we still register the route
# but return *501 Not Implemented* so monitoring can detect the misconfig.


router = APIRouter(tags=["metrics"], include_in_schema=False)
logger = logging.getLogger(__name__)


def _metrics_access_allowed(request: Request) -> bool:
    """Gate /metrics so it is not a public scrape/info-leak + DB-load surface.

    Allowed for: direct loopback callers (only when no public origin is
    configured, and never for a forwarded request or a foreign Host name, since
    a reverse proxy makes public traffic look loopback), a caller presenting
    LONGHOUSE_METRICS_TOKEN (Authorization: Bearer / X-Metrics-Token), or the
    internal API secret. Otherwise denied. auth_disabled is NOT a remote bypass,
    which is why HostGuardMiddleware leaves this path to this gate.
    """
    settings = get_settings()

    public_origin_configured = bool(settings.public_site_url or settings.app_public_url or settings.public_api_url)
    if not public_origin_configured and is_direct_loopback_request(request):
        return True

    metrics_token = os.environ.get("LONGHOUSE_METRICS_TOKEN", "").strip()
    if metrics_token:
        presented = request.headers.get("X-Metrics-Token") or ""
        auth_header = request.headers.get("Authorization") or ""
        if auth_header.lower().startswith("bearer "):
            presented = presented or auth_header[7:].strip()
        if presented and hmac.compare_digest(presented.encode("utf-8"), metrics_token.encode("utf-8")):
            return True

    internal = request.headers.get("X-Internal-Token")
    if (
        internal
        and settings.internal_api_secret
        and hmac.compare_digest(internal.encode("utf-8"), settings.internal_api_secret.encode("utf-8"))
    ):
        return True

    return False


def _refresh_dynamic_gauges() -> None:
    # Scrapes must remain bounded. In particular, do not run historical
    # session-observation/liveness audits here: the runtime's /metrics endpoint
    # is also the lightweight load-observability input during a busy ingest.
    # God-view only reads current serializer/WAL/live-store state and guards its
    # own failures so a bad read never blocks the rest of the scrape.
    try:
        from zerg.services.godview_metrics import refresh_godview_gauges

        refresh_godview_gauges()
    except Exception:
        from zerg.metrics import telemetry_health

        telemetry_health.labels(component="godview_refresh").set(0.0)
        logger.exception("Failed to refresh god-view gauges")
    try:
        from zerg.build_info import load
        from zerg.metrics import build_identity_info
        from zerg.metrics import telemetry_health
        from zerg.metrics import telemetry_last_success_timestamp_seconds

        build = load()
        build_identity_info.labels(build.version, build.commit, build.channel, str(build.dirty).lower()).set(1)
        telemetry_health.labels(component="build_identity").set(1.0)
        telemetry_last_success_timestamp_seconds.labels(component="build_identity").set(time.time())
    except Exception:
        from zerg.metrics import telemetry_health

        telemetry_health.labels(component="build_identity").set(0.0)
        logger.exception("Failed to refresh build identity gauge")


try:
    from prometheus_client import CONTENT_TYPE_LATEST  # type: ignore
    from prometheus_client import generate_latest  # type: ignore

    @router.get("/metrics")
    def metrics(request: Request) -> Response:  # noqa: D401 – external signature
        # Deny (404, hide existence) before doing any DB work on the refresh.
        if not _metrics_access_allowed(request):
            raise HTTPException(status_code=status.HTTP_404_NOT_FOUND)
        from zerg.metrics import telemetry_health
        from zerg.metrics import telemetry_last_success_timestamp_seconds

        telemetry_health.labels(component="metrics_export").set(1.0)
        telemetry_last_success_timestamp_seconds.labels(component="metrics_export").set(time.time())
        _refresh_dynamic_gauges()
        return Response(generate_latest(), media_type=CONTENT_TYPE_LATEST)

except ModuleNotFoundError:  # pragma: no cover – metrics disabled

    @router.get("/metrics")
    def metrics_na(request: Request) -> Response:  # noqa: D401 – external signature
        """Return 501 if prometheus_client is missing — still access-gated."""
        if not _metrics_access_allowed(request):
            raise HTTPException(status_code=status.HTTP_404_NOT_FOUND)
        return Response(
            content='{"error": "prometheus_client not installed"}',
            media_type="application/json",
            status_code=501,
        )
