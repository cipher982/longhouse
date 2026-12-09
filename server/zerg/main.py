# E2E log suppression: only active when E2E_LOG_SUPPRESS=1 for test runs

# CRITICAL: Load environment variables FIRST - before ANY other imports that might use os.getenv()
# A .env file supplies defaults only. Explicit process configuration always wins.
import json

from dotenv import load_dotenv

load_dotenv(override=False)

# fmt: off
# ruff: noqa: E402
import asyncio

from zerg.config import get_settings
from zerg.config import resolve_cors_origins
from zerg.config import validate_public_origin_config
from zerg.database import refresh_database_settings_from_env

_settings = get_settings()
refresh_database_settings_from_env()

if _settings.e2e_log_suppress:
    from zerg.e2e_logging_hacks import silence_info_logs

    silence_info_logs()

import logging
from pathlib import Path

from zerg.utils.media_types import register_missing_media_types

register_missing_media_types()

from fastapi import Depends
from fastapi import FastAPI
from fastapi import HTTPException
from fastapi import Response
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import PlainTextResponse
from fastapi.staticfiles import StaticFiles

# Logging configuration
from zerg.dependencies.browser_auth import get_current_browser_user_id_short_lived
from zerg.frontend_pages import app_shell_html
from zerg.frontend_pages import prerendered_page
from zerg.logging_config import configure_logging
from zerg.services.avatar_storage import avatar_storage_dir

configure_logging(_settings.log_level)

logger = logging.getLogger(__name__)

# Static/frontend paths
if Path("/app").exists() and Path(__file__).resolve().parent.parent == Path("/app"):
    BASE_DIR = Path("/app")
else:
    BASE_DIR = Path(__file__).resolve().parent.parent.parent

STATIC_DIR = BASE_DIR / "static"
AVATARS_DIR = avatar_storage_dir()


def _get_frontend_dist_path() -> tuple[Path | None, str]:
    """Locate the frontend dist directory."""
    try:
        import importlib.resources

        pkg_dist = importlib.resources.files("zerg").joinpath("_frontend_dist")
        dist_path = Path(str(pkg_dist))
        if dist_path.is_dir() and (dist_path / "index.html").exists():
            return dist_path, "bundled"
    except (ImportError, TypeError, AttributeError, FileNotFoundError, OSError):
        pass

    dev_dist = Path(__file__).resolve().parent.parent.parent / "web" / "dist"
    if dev_dist.is_dir() and (dev_dist / "index.html").exists():
        return dev_dist, "local"

    docker_dist = Path("/app/web/dist")
    if docker_dist.is_dir() and (docker_dist / "index.html").exists():
        return docker_dist, "docker"

    return None, "none"


FRONTEND_DIST_DIR, FRONTEND_SOURCE = _get_frontend_dist_path()


def _frontend_static_cache_control(static_file: Path, frontend_dist_dir: Path) -> str:
    """Return cache headers for a concrete frontend static file."""
    try:
        rel = static_file.relative_to(frontend_dist_dir).as_posix()
    except ValueError:
        rel = static_file.name

    if rel.startswith("assets/"):
        return "public, max-age=31536000, immutable"

    return "public, max-age=86400, stale-while-revalidate=604800"

# --- Router imports ---
from zerg.constants import MODELS_PREFIX

# Lifespan
from zerg.lifespan import _enforce_single_tenant_startup  # noqa: F401 — re-exported for tests
from zerg.lifespan import lifespan

# OpenAPI
from zerg.openapi_schema import build_api_openapi_schema
from zerg.openapi_schema import export_openapi_schema
from zerg.routers.admin import router as admin_router
from zerg.routers.agents_backfill import router as agents_backfill_router
from zerg.routers.agents_control import router as agents_control_router
from zerg.routers.agents_machine_presence import router as agents_machine_presence_router
from zerg.routers.agents_machines import router as agents_machines_router
from zerg.routers.agents_media import browser_router as media_router
from zerg.routers.agents_providers import router as agents_providers_router
from zerg.routers.agents_search import router as agents_search_router
from zerg.routers.agents_sessions import router as agents_sessions_router
from zerg.routers.agents_state_diagnostics import health_router as agents_state_diagnostics_health_router
from zerg.routers.agents_state_diagnostics import router as agents_state_diagnostics_router
from zerg.routers.agents_storage_v2 import router as agents_storage_v2_router
from zerg.routers.auth import router as auth_router
from zerg.routers.bug_reports import agents_router as agents_bug_reports_router
from zerg.routers.bug_reports import router as bug_reports_router
from zerg.routers.device_tokens import agents_router as agents_device_tokens_router
from zerg.routers.device_tokens import router as device_tokens_router
from zerg.routers.health import router as health_router
from zerg.routers.heartbeat import router as heartbeat_router
from zerg.routers.internal_deployments import router as internal_deployments_router
from zerg.routers.internal_funnel import router as internal_funnel_router
from zerg.routers.internal_machine_summary_token import router as internal_machine_summary_token_router
from zerg.routers.machine_sign_in import router as machine_sign_in_router
from zerg.routers.metrics import router as metrics_router
from zerg.routers.models import router as models_router
from zerg.routers.observability import agents_router as agents_observability_router
from zerg.routers.observability import router as observability_router
from zerg.routers.ops import beacon_router as ops_beacon_router
from zerg.routers.ops import router as ops_router
from zerg.routers.permission_gate import router as permission_gate_router
from zerg.routers.presence import router as presence_router
from zerg.routers.runtime import router as runtime_router
from zerg.routers.session_chat import agents_router as agents_session_chat_router
from zerg.routers.session_chat import router as session_chat_router
from zerg.routers.session_inputs_attachments import agents_router as agents_session_inputs_attachments_router
from zerg.routers.session_inputs_attachments import router as session_inputs_attachments_router
from zerg.routers.speed import router as speed_router
from zerg.routers.system import router as system_router
from zerg.routers.telemetry import admin_router as telemetry_admin_router
from zerg.routers.telemetry import beacon_router as telemetry_beacon_router
from zerg.routers.telemetry import canary_router as telemetry_canary_router
from zerg.routers.timeline import router as timeline_router
from zerg.routers.timeline import timeline_stream_router
from zerg.routers.user_data import router as user_data_router
from zerg.routers.users import router as users_router
from zerg.routers.websocket import router as websocket_router
from zerg.services.public_downloads import PublicDownloadUnavailable
from zerg.services.public_downloads import download_macos_desktop_app_response

# ---------------------------------------------------------------------------
# FastAPI application
# ---------------------------------------------------------------------------

# Docs and the raw schema describe the whole /api/agents/* machine surface and
# load an unpinned CDN bundle on the origin that holds longhouse_session. Keep
# them for local work; never expose them on a deployed instance.
#
# Gate on an explicit development signal only. AUTH_DISABLED is not one: a
# public no-auth deployment is supported (LONGHOUSE_ALLOW_PUBLIC_NO_AUTH, see
# docker/runtime.dockerfile) and DEMO_MODE implies auth_disabled too, so
# including it published the whole inventory in exactly the configuration that
# has nothing else in front of it. scripts/dev/dev-demo.sh exports DEV_ADMIN=1, so
# local dev keeps /docs; .env.example ships it commented out, because that file
# gets copied to real deployments.
_docs_enabled = _settings.testing or _settings.dev_admin

app = FastAPI(
    redirect_slashes=True,
    lifespan=lifespan,
    docs_url="/docs" if _docs_enabled else None,
    redoc_url="/redoc" if _docs_enabled else None,
    openapi_url="/openapi.json" if _docs_enabled else None,
)


from zerg.middleware.runtime_write_admission import RuntimeWriteAdmissionMiddleware

# Never register a BaseHTTPMiddleware (`@app.middleware("http")`) here: it
# re-streams every response, which turns off JSON compression for all of them.
app.add_middleware(RuntimeWriteAdmissionMiddleware)


api_app = FastAPI(
    redirect_slashes=True,
    docs_url="/docs" if _docs_enabled else None,
    redoc_url="/redoc" if _docs_enabled else None,
    openapi_url="/openapi.json" if _docs_enabled else None,
)

from zerg.routers.backpressure import install_catalog_error_handlers

install_catalog_error_handlers(api_app)


# OpenAPI schema export
def custom_openapi():
    if app.openapi_schema:
        return app.openapi_schema

    openapi_schema = build_api_openapi_schema(api_app)

    try:
        schema_path = export_openapi_schema(openapi_schema)
        print(f"✅ OpenAPI schema exported to {schema_path}")
    except Exception as e:
        print(f"⚠️  Could not export OpenAPI schema: {e}")

    app.openapi_schema = openapi_schema
    return openapi_schema


app.openapi = custom_openapi

# ---------------------------------------------------------------------------
# Middleware
# ---------------------------------------------------------------------------
cors_origins = resolve_cors_origins(_settings)
if _settings.allowed_cors_origins.strip():
    logger.info(f"CORS configured with explicit origins: {cors_origins}")
elif _settings.auth_disabled:
    logger.info(f"CORS configured for dev defaults: {cors_origins}")
else:
    logger.warning(
        "ALLOWED_CORS_ORIGINS is not set with auth enabled. "
        "CORS is derived from PUBLIC_SITE_URL/APP_PUBLIC_URL if present, "
        "otherwise defaults to localhost."
    )

for warning in validate_public_origin_config(_settings, cors_origins):
    logger.warning(warning)

app.add_middleware(
    CORSMiddleware,
    allow_origins=cors_origins,
    allow_credentials=True,
    allow_methods=["*"],
    allow_headers=["*"],
    expose_headers=["*"],
)

if _settings.demo_mode:
    from zerg.middleware.demo_guard import DemoGuardMiddleware

    app.add_middleware(DemoGuardMiddleware)

# User uploads belong to the durable data root, not the application checkout.
# Keep the more specific route before the general static mount.
app.mount("/static/avatars", StaticFiles(directory=str(AVATARS_DIR), check_dir=False), name="avatars")
# Static assets are optional at API-process startup (the hosted image and local
# dev compose mount them separately). Importing the Runtime Host must never
# write into its source checkout merely to make this mount possible.
app.mount("/static", StaticFiles(directory=str(STATIC_DIR), check_dir=False), name="static")

from zerg.middleware.no_cache_static import NoCacheStaticMiddleware

app.add_middleware(NoCacheStaticMiddleware)

from zerg.middleware.request_timeout import RequestTimeoutMiddleware

app.add_middleware(RequestTimeoutMiddleware)

from zerg.middleware.test_worker_routing import E2EWorkerRoutingMiddleware

app.add_middleware(E2EWorkerRoutingMiddleware, enabled=_settings.testing)

from zerg.middleware.safe_error_response import SafeErrorResponseMiddleware

app.add_middleware(SafeErrorResponseMiddleware, cors_origins=cors_origins)

from zerg.middleware.host_guard import HostGuardMiddleware
from zerg.middleware.host_guard import public_no_auth_opted_in

app.add_middleware(HostGuardMiddleware, allow_any_host=_settings.demo_mode or public_no_auth_opted_in())

from zerg.middleware.body_size_limit import BodySizeLimitMiddleware

app.add_middleware(BodySizeLimitMiddleware)

from zerg.middleware.security_headers import SecurityHeadersMiddleware

# The landing page (and its live demo sandbox) renders at /landing everywhere,
# at / on a multi-user instance, and on every path of the public demo site.
# Only the public site is meant to be indexed.
app.add_middleware(
    SecurityHeadersMiddleware,
    analytics_script_src=_settings.umami_script_src,
    live_demo_paths=None if _settings.demo_mode else frozenset({"/landing"} if _settings.single_tenant else {"/landing", "/"}),
    noindex=not _settings.demo_mode,
)

from zerg.middleware.json_compression import JSONCompressionMiddleware

app.add_middleware(JSONCompressionMiddleware)

from zerg.middleware.access_log import AccessLogMiddleware

app.add_middleware(AccessLogMiddleware)

from zerg.middleware.forwarded_proto import ForwardedProtoMiddleware
from zerg.middleware.request_metrics import RequestMetricsMiddleware

# Before anything reads the scheme (HSTS, redirects); see the module for why
# only the scheme and never the client address.
app.add_middleware(ForwardedProtoMiddleware)

# Outermost, so the histogram includes every middleware's cost. It reads the
# route template the inner routers stamp on the shared scope.
app.add_middleware(RequestMetricsMiddleware)

from zerg.middleware.request_id import RequestIdMiddleware

# Truly outermost: mints or accepts X-Longhouse-Request-Id for every request and
# websocket handshake so each log record and response carries it.
app.add_middleware(RequestIdMiddleware)

# ---------------------------------------------------------------------------
# API routers
# ---------------------------------------------------------------------------
api_app.include_router(models_router, prefix=MODELS_PREFIX)
api_app.include_router(websocket_router)
api_app.include_router(admin_router)
api_app.include_router(auth_router)
api_app.include_router(users_router)
api_app.include_router(user_data_router)
api_app.include_router(system_router)
api_app.include_router(ops_router)
api_app.include_router(ops_beacon_router)
api_app.include_router(telemetry_beacon_router)
api_app.include_router(telemetry_admin_router)
api_app.include_router(telemetry_canary_router)
api_app.include_router(bug_reports_router)
api_app.include_router(agents_bug_reports_router)
api_app.include_router(observability_router)
api_app.include_router(agents_observability_router)
api_app.include_router(speed_router)
api_app.include_router(media_router)
api_app.include_router(session_chat_router)
api_app.include_router(agents_session_chat_router)
api_app.include_router(session_inputs_attachments_router)
api_app.include_router(agents_session_inputs_attachments_router)
api_app.include_router(timeline_stream_router)
api_app.include_router(timeline_router)
api_app.include_router(machine_sign_in_router)
api_app.include_router(agents_control_router)
api_app.include_router(agents_machine_presence_router)
api_app.include_router(agents_machines_router)
api_app.include_router(agents_providers_router)
api_app.include_router(agents_search_router)
api_app.include_router(agents_sessions_router)
api_app.include_router(agents_state_diagnostics_health_router)
api_app.include_router(agents_state_diagnostics_router)
api_app.include_router(agents_storage_v2_router)
api_app.include_router(agents_backfill_router)
api_app.include_router(heartbeat_router)
api_app.include_router(presence_router)
api_app.include_router(permission_gate_router)
api_app.include_router(runtime_router)
api_app.include_router(device_tokens_router)
api_app.include_router(agents_device_tokens_router)
api_app.include_router(health_router)

# metrics on parent app (Prometheus expects /metrics at root)
app.include_router(metrics_router)

api_app.include_router(internal_deployments_router)
api_app.include_router(internal_funnel_router)
api_app.include_router(internal_machine_summary_token_router)
app.mount("/api", api_app)

# ---------------------------------------------------------------------------
# Dynamic config.js
# ---------------------------------------------------------------------------


@app.get("/config.js", include_in_schema=False)
async def serve_config_js():

    base_url = _settings.app_public_url or _settings.public_site_url or ""
    ws_scheme = "wss" if base_url.startswith("https") else "ws"
    ws_host = ""
    if base_url:
        from urllib.parse import urlparse as _urlparse

        parsed = _urlparse(base_url)
        ws_host = f"{ws_scheme}://{parsed.netloc}"

    from zerg.models_config import is_capability_available

    _emb_avail_bool = is_capability_available("embedding")
    google_client_id = "" if _settings.control_plane_url else (_settings.google_client_id or "")
    runtime_config = {
        "API_BASE_URL": "/api",
        "WS_BASE_URL": ws_host or "",
        "__APP_MODE__": _settings.app_mode.value,
        "__GOOGLE_CLIENT_ID__": google_client_id,
        # A Runtime Host is one person's, auth or not: "/" is the timeline. The
        # local trial runs with auth disabled and must not open on marketing;
        # the landing page stays reachable at /landing.
        "__SINGLE_TENANT__": _settings.single_tenant,
        "__EMBEDDINGS_AVAILABLE__": _emb_avail_bool,
        "__UMAMI_WEBSITE_ID__": _settings.umami_website_id or "",
        "__UMAMI_SCRIPT_SRC__": _settings.umami_script_src or "",
        "__UMAMI_DOMAINS__": _settings.umami_domains or "",
        "__UMAMI_TAG__": _settings.umami_tag or "prod",
    }
    js = "".join(f"window.{key}={json.dumps(value)};\n" for key, value in runtime_config.items())
    return Response(
        content=js,
        media_type="application/javascript",
        headers={"Cache-Control": "no-store, no-cache, must-revalidate"},
    )


# HEAD too: link checkers and crawlers probe with it, and a 405 on the landing
# page reads as a broken site.
@app.api_route("/", methods=["GET", "HEAD"], include_in_schema=False)
async def read_root():
    if FRONTEND_DIST_DIR is not None:
        from fastapi.responses import FileResponse

        index_path = prerendered_page(FRONTEND_DIST_DIR, "/", app_mode=_settings.app_mode)
        if index_path is not None:
            return FileResponse(index_path, media_type="text/html", headers=_NO_STORE)
        shell = _app_shell_response(FRONTEND_DIST_DIR / "index.html")
        if shell is not None:
            return shell

    return {"message": "Longhouse API is running"}


_NO_STORE = {"Cache-Control": "no-store, no-cache, must-revalidate"}


def _app_shell_response(index_path: Path) -> Response | None:
    """The SPA shell; a Runtime Host strips the public site's marketing tags."""
    from fastapi.responses import FileResponse

    if not index_path.is_file():
        return None
    if _settings.demo_mode:
        return FileResponse(index_path, media_type="text/html", headers=_NO_STORE)
    return Response(content=app_shell_html(index_path), media_type="text/html", headers=_NO_STORE)


if not _settings.demo_mode:
    # Only the public site is meant for search engines. Its robots.txt and
    # sitemap.xml (web/public) list longhouse.ai pages, which a Runtime Host
    # must not advertise.
    @app.api_route("/robots.txt", methods=["GET", "HEAD"], include_in_schema=False)
    async def runtime_host_robots_txt():
        return PlainTextResponse("User-agent: *\nDisallow: /\n", headers={"Cache-Control": "public, max-age=3600"})

    @app.api_route("/sitemap.xml", methods=["GET", "HEAD"], include_in_schema=False)
    async def runtime_host_sitemap_xml():
        return PlainTextResponse("Not found\n", status_code=404)


@app.get("/download/macos", include_in_schema=False)
async def download_macos_desktop_app():
    try:
        return await download_macos_desktop_app_response()
    except PublicDownloadUnavailable as exc:
        logger.warning("Public macOS download unavailable: %s", exc)
        raise HTTPException(status_code=503, detail={"code": "download_unavailable", "message": str(exc)}) from exc


# A short link is a convenience, not a capability. Below 8 hex chars the route
# stops resolving links and starts enumerating the instance.
SHORT_LINK_MIN_PREFIX = 8


@app.get("/s/{prefix}", include_in_schema=False)
async def short_session_link(
    prefix: str,
    owner_id: int = Depends(get_current_browser_user_id_short_lived),
):
    """Resolve a short session link (/s/<id-prefix>) to the full timeline URL.

    Lets the CLI print a clean `https://host/s/111a5a5d` instead of the full
    UUID. Session ids are hyphenated CHAR(36) strings, so a left-anchored prefix
    match is exact for the launch case (first 8 hex chars). On an ambiguous or
    missing prefix we fall back to the timeline home rather than guessing.
    """
    from fastapi.responses import RedirectResponse

    from zerg.routers.backpressure import catalog_read_unavailable
    from zerg.services.catalog_read_gateway import CatalogReadError
    from zerg.services.catalog_read_gateway import resolve_session_prefix

    cleaned = (prefix or "").strip().lower()
    if len(cleaned) < SHORT_LINK_MIN_PREFIX or any(ch not in "0123456789abcdef-" for ch in cleaned):
        return RedirectResponse(url="/timeline", status_code=302)

    try:
        resolution = await asyncio.to_thread(resolve_session_prefix, cleaned, owner_id=owner_id)
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    if resolution.get("status") == "unique":
        session = resolution.get("session") or {}
        return RedirectResponse(url=f"/timeline/{session.get('session_id')}", status_code=302)
    # zero matches or an ambiguous prefix -> timeline home, no guessing
    return RedirectResponse(url="/timeline", status_code=302)


@app.get("/s/{prefix}/preview", include_in_schema=False)
async def short_session_link_preview(
    prefix: str,
    owner_id: int = Depends(get_current_browser_user_id_short_lived),
):
    """Owner-scoped metadata for a short-link session preview.

    Returns only the provider, device label, timing, and owner display info —
    never transcript, project, cwd, summary, or any content-derived field.

    Same prefix resolution rules as /s/{prefix}: zero or ambiguous matches
    return 404 (don't guess, don't leak existence).
    """
    from fastapi.responses import JSONResponse

    from zerg.routers.backpressure import catalog_read_unavailable
    from zerg.services.catalog_read_gateway import CatalogReadError
    from zerg.services.catalog_read_gateway import resolve_session_prefix

    cleaned = (prefix or "").strip().lower()
    if len(cleaned) < SHORT_LINK_MIN_PREFIX or any(ch not in "0123456789abcdef-" for ch in cleaned):
        raise HTTPException(status_code=404, detail="Session not found")

    try:
        resolution = await asyncio.to_thread(resolve_session_prefix, cleaned, owner_id=owner_id)
    except CatalogReadError as exc:
        raise catalog_read_unavailable(exc) from exc
    if resolution.get("status") != "unique":
        raise HTTPException(status_code=404, detail="Session not found")
    session = resolution.get("session") or {}
    owner = resolution.get("owner") or {}
    session_payload = {
        "session_id": session.get("session_id"),
        "provider": session.get("provider"),
        "device_name": session.get("device_name"),
        "started_at": session.get("started_at"),
        "ended_at": session.get("ended_at"),
        "owner_display_name": owner.get("display_name"),
    }

    return JSONResponse(
        content=session_payload,
        headers={"Cache-Control": "private, no-store"},
    )


# ---------------------------------------------------------------------------
# Frontend static serving (MUST be last - catch-all route)
# ---------------------------------------------------------------------------
if FRONTEND_DIST_DIR is not None:
    _assets_dir = FRONTEND_DIST_DIR / "assets"
    if _assets_dir.is_dir():
        app.mount("/assets", StaticFiles(directory=str(_assets_dir)), name="frontend_assets")

    app.mount("/frontend-static", StaticFiles(directory=str(FRONTEND_DIST_DIR)), name="frontend_root")

    _frontend_dist_resolved = FRONTEND_DIST_DIR.resolve()

    @app.api_route("/{path:path}", methods=["GET", "HEAD"], include_in_schema=False)
    async def serve_spa(path: str):
        from fastapi.responses import FileResponse
        from fastapi.responses import RedirectResponse

        def _serve_index() -> Response:
            shell = _app_shell_response(_frontend_dist_resolved / "index.html")
            return shell if shell is not None else RedirectResponse(url="/")

        if ".." in path or path.startswith("/"):
            return _serve_index()

        try:
            static_file = (_frontend_dist_resolved / path).resolve()
            if static_file.is_relative_to(_frontend_dist_resolved) and static_file.is_file():
                return FileResponse(
                    static_file,
                    headers={"Cache-Control": _frontend_static_cache_control(static_file, _frontend_dist_resolved)},
                )
        except (ValueError, OSError):
            pass

        page = prerendered_page(_frontend_dist_resolved, path, app_mode=_settings.app_mode)
        if page is not None:
            return FileResponse(
                page,
                media_type="text/html",
                headers={"Cache-Control": "no-store, no-cache, must-revalidate"},
            )

        return _serve_index()

    logger.info(f"Frontend catch-all route registered (FRONTEND_DIST_DIR={FRONTEND_DIST_DIR})")
