"""Health, liveness, and readiness endpoints.

Extracted from main.py — these probe endpoints are logically separate
from the app factory and router registration.
"""

import asyncio
import hmac
import os
import time
from pathlib import Path

from fastapi import APIRouter
from fastapi import Request
from fastapi.responses import JSONResponse

from zerg.config import get_settings
from zerg.middleware.host_guard import is_direct_loopback_request

router = APIRouter(tags=["health"])

CATALOG_HEALTH_TIMEOUT_SECONDS = 0.25
_ARCHIVE_DEGRADABLE_WRITER_LABELS = {
    "archive-primary-manifest",
    "heartbeat-bookkeeping",
    "ingest",
    "ingest-replay",
    "ingest-scan",
    "live-archive-drain",
}


def _write_serializer_stale_active_ms() -> float:
    return float(os.getenv("LONGHOUSE_WRITE_SERIALIZER_STALE_ACTIVE_MS", "300000"))


def _write_serializer_stale_queue_depth() -> int:
    return int(os.getenv("LONGHOUSE_WRITE_SERIALIZER_STALE_QUEUE_DEPTH", "5"))


def _serializer_metrics_check(serializer_getter_name: str) -> tuple[bool, dict]:
    try:
        import zerg.services.write_serializer as write_serializer

        ws = getattr(write_serializer, serializer_getter_name)()
        if not ws.is_configured:
            return False, {"status": "skip", "reason": "not configured"}
        metrics = ws.get_metrics()
        writer_stale = (
            bool(metrics.get("writer_active"))
            and int(metrics.get("queue_depth") or 0) >= _write_serializer_stale_queue_depth()
            and float(metrics.get("active_age_ms") or 0.0) >= _write_serializer_stale_active_ms()
        )
        return writer_stale, {"status": "fail" if writer_stale else "pass", **metrics}
    except Exception as e:
        return False, {"status": "warn", "error": str(e)}


def _write_serializer_stall_check() -> tuple[bool, dict]:
    return _serializer_metrics_check("get_write_serializer")


def _live_write_serializer_check() -> tuple[bool, dict]:
    return _serializer_metrics_check("get_live_write_serializer")


def _archive_wal_pressure_payload(wal_bytes: int | None) -> dict[str, object]:
    from zerg.services.archive_pressure import evaluate_archive_wal_pressure

    payload = evaluate_archive_wal_pressure(wal_bytes).as_health_payload()
    if payload.get("shed"):
        payload["archive_degraded"] = True
    return payload


def recall_projection_check(socket_path) -> dict:
    """Count sessions recall can no longer catch up on by retrying.

    A session whose search or embedding pass fails every retry stays out of
    recall indefinitely while coverage only says "lagging". Surface the count
    of lagging sessions with PROJECTOR_STUCK_FAILURES failures in a row.
    """

    from zerg.catalogd.client import call_catalogd_sync
    from zerg.embedding_space import EMBEDDING_PROJECTOR_ID

    stuck: dict[str, int] = {}
    for projector in ("search-v2", EMBEDDING_PROJECTOR_ID):
        coverage = call_catalogd_sync(
            socket_path,
            "projector.coverage.read.v2",
            params={"projector": projector},
            timeout_seconds=CATALOG_HEALTH_TIMEOUT_SECONDS,
        )
        stuck[projector] = int(coverage.get("stuck_count") or 0)
    return {"status": "warn" if any(stuck.values()) else "pass", "stuck_sessions": stuck}


def catalog_reader_check(socket_path) -> dict:
    """Grade the read-only catalog reader: pass when a compatible reader answers, else warn."""

    from zerg.catalogd.client import call_catalogd_sync
    from zerg.catalogd.schema import catalog_reader_ping_is_compatible

    try:
        ping = call_catalogd_sync(socket_path, "ping.v2", timeout_seconds=CATALOG_HEALTH_TIMEOUT_SECONDS)
    except Exception as exc:
        return {"status": "warn", "error": type(exc).__name__}
    return {"status": "pass" if catalog_reader_ping_is_compatible(ping) else "warn", "pid": ping.get("pid")}


def _request_is_trusted(request: Request) -> bool:
    """Return True when the caller may see verbose, infra-revealing health detail.

    Verbose health (DB path, email addresses, migration log, env specifics) is
    operator information. Expose it only to:
      - loopback callers (local operator / same-host probes), or
      - an authenticated admin browser session, or
      - a caller presenting the internal API secret.
    Public/unauthenticated callers get a minimal status body.
    """
    settings = get_settings()

    # Loopback is trusted ONLY when the server is not reachable behind a public
    # origin. When a public URL/domain is configured (the documented Caddy
    # `reverse_proxy 127.0.0.1:8080` topology), proxied public requests arrive
    # from 127.0.0.1 too, so loopback is no longer a safe trust signal — fall
    # through to the explicit token/admin checks instead. Without a public URL
    # a same-host proxy is still possible, so a forwarded request or a foreign
    # Host name is never treated as a local operator.
    public_origin_configured = bool(settings.public_site_url or settings.app_public_url or settings.public_api_url)
    if not public_origin_configured and is_direct_loopback_request(request):
        return True

    # NB: `auth_disabled` does NOT grant trust on its own — a --allow-public-no-auth
    # instance is network-reachable. Trust comes only from loopback (no public
    # origin), an explicit internal/metrics token, or an authenticated admin.
    internal = request.headers.get("X-Internal-Token")
    if (
        internal
        and settings.internal_api_secret
        and hmac.compare_digest(internal.encode("utf-8"), settings.internal_api_secret.encode("utf-8"))
    ):
        return True

    # Authenticated admin browser session — ONLY when auth is enabled. On an
    # auth-disabled instance (the public demo / --allow-public-no-auth) the
    # browser-auth helper returns the dev admin user for ANY request, which would
    # grant verbose health to every anonymous caller. So a real admin session can
    # only be a trust signal when auth is actually enforced.
    if not settings.auth_disabled:
        try:
            from zerg.dependencies.browser_auth import _get_browser_session_user

            user = _get_browser_session_user(request)
            if user is not None and getattr(user, "role", "USER") == "ADMIN":
                return True
        except Exception:
            pass

    return False


@router.get("/health/db", operation_id="health_db_check")
def health_db(request: Request):
    """Database readiness check - verifies the catalog is answering.

    Returns ready/error. The catalog ping payload is operator-only; untrusted
    callers get a bare status so this isn't a public schema-disclosure surface.
    """
    trusted = _request_is_trusted(request)
    try:
        from zerg.catalogd.client import call_catalogd_sync
        from zerg.catalogd.schema import catalogd_ping_is_compatible
        from zerg.services.catalogd_supervisor import catalogd_paths

        _database_path, catalog_socket = catalogd_paths()
        ping = call_catalogd_sync(catalog_socket, "ping.v2", timeout_seconds=CATALOG_HEALTH_TIMEOUT_SECONDS)
        # `ready` alone is not readiness: catalogd sets it true on every
        # successful ping, so an incompatible peer answers like a healthy one.
        if not catalogd_ping_is_compatible(ping):
            raise RuntimeError("catalog not ready")
        return {"status": "ready", "catalog": ping} if trusted else {"status": "ready"}
    except Exception:
        return JSONResponse(status_code=503, content={"status": "error", "detail": "Catalog connection failed"})


_SERVED_HEALTH_TTL_SECONDS = 5.0
_served_health_lock: asyncio.Lock | None = None
_served_health_cache: tuple[float, int, dict] | None = None


@router.get("/health/served", operation_id="health_served_check", include_in_schema=False)
async def health_served():
    """Run the reads a timeline page and a session page run, and say only whether they worked.

    /health can say healthy while the catalog is still repairing and every session list answers 503 (the window
    after a cutover). The Release workflow polls this after dogfood reopens. It reads one session in-process, as
    its owner, and returns a verdict and a duration only: no ids, counts or titles. One read at a time, and an
    answer is reused for a few seconds, so polling it cannot load the tenant.
    """
    global _served_health_lock, _served_health_cache
    if _served_health_lock is None:
        _served_health_lock = asyncio.Lock()
    async with _served_health_lock:
        cached = _served_health_cache
        if cached and time.monotonic() - cached[0] < _SERVED_HEALTH_TTL_SECONDS:
            return JSONResponse(status_code=cached[1], content=cached[2])
        started = time.monotonic()
        try:
            from zerg.catalogd.schema import catalogd_ping_is_compatible
            from zerg.routers.internal_deployments import _catalog_consistency_read
            from zerg.routers.internal_deployments import _served_reads
            from zerg.services.catalogd_supervisor import catalogd_paths

            _database_path, catalog_socket = catalogd_paths()
            snapshot = await _catalog_consistency_read(catalog_socket)
            if not catalogd_ping_is_compatible(snapshot):
                raise RuntimeError("catalog not ready")
            await _served_reads(snapshot.get("probe_session"))
            status, body = 200, {"status": "pass"}
        except Exception as exc:  # noqa: BLE001 - any failure is the verdict; the detail stays in the log
            status, body = 503, {"status": "fail", "error": type(exc).__name__}
        body["elapsed_ms"] = round((time.monotonic() - started) * 1000)
        _served_health_cache = (time.monotonic(), status, body)
        return JSONResponse(status_code=status, content=body)


@router.get("/livez", operation_id="livez_check_get")
@router.head("/livez", operation_id="livez_check_head", include_in_schema=False)
def livez_check():
    """Liveness probe: process is up and serving requests."""
    return {"status": "ok"}


@router.get("/readyz", operation_id="readyz_check_get")
@router.head("/readyz", operation_id="readyz_check_head", include_in_schema=False)
def readyz_check():
    """Readiness probe: returns 503 when core dependencies are unavailable.

    Readiness is catalog readiness: catalogd owns the database, so a compatible
    ping over its socket is the whole check. The probe carries a short timeout
    so it never blocks behind a long write transaction.
    """
    _settings = get_settings()

    if not _settings.testing:
        catalogd_ready = False
        try:
            from zerg.catalogd.client import call_catalogd_sync
            from zerg.catalogd.schema import catalogd_ping_is_compatible
            from zerg.services.catalogd_supervisor import catalogd_paths

            _database_path, catalog_socket = catalogd_paths()
            ping = call_catalogd_sync(catalog_socket, "ping.v2", timeout_seconds=CATALOG_HEALTH_TIMEOUT_SECONDS)
            catalogd_ready = catalogd_ping_is_compatible(ping)
        except Exception:
            catalogd_ready = False
        if not catalogd_ready:
            return JSONResponse(
                status_code=503,
                content={"status": "unhealthy", "reason": "catalog_unavailable"},
            )

    return {"status": "ok"}


@router.get("/health", operation_id="health_check_get")
@router.head("/health", operation_id="health_check_head", include_in_schema=False)
def health_check(request: Request):
    """Health probe: core dependencies are available.

    Returns HTTP 503 when any critical check fails so monitors and the README
    smoke test (`curl -sf`) correctly treat an unhealthy body as a failure.

    Verbose, infra-revealing detail (DB path, email addresses, migration log,
    env specifics) is included only for trusted callers (loopback, admin
    session, or internal token); public callers get a minimal status body.
    """
    from zerg.build_info import BuildIdentityMissing
    from zerg.build_info import load as load_build_identity

    _settings = get_settings()
    trusted = _request_is_trusted(request)
    health_status = {"status": "healthy", "message": "Longhouse API is running"}
    # The names of the checks that moved status off healthy. Names only, no detail, so they are public:
    # a deploy smoke reading this anonymously can say which check degraded instead of just "degraded".
    reasons: list[str] = []
    from zerg.services.runtime_admission import runtime_admission

    runtime = runtime_admission()
    health_status["runtime"] = {"epoch": runtime.runtime_epoch, "admission": runtime.admission}
    from zerg.frontend_pages import frontend_assets
    from zerg.main import FRONTEND_DIST_DIR

    health_status["frontend_assets"] = frontend_assets(FRONTEND_DIST_DIR)

    # `critical_failure` drives the HTTP 503: only hard infra failures (catalog,
    # environment, single-tenant) make the service "down". A missing build
    # identity flips overall status to unhealthy for operator signal but is NOT
    # critical (it is legitimately absent in source/dev installs), so it must not
    # 503 the README from-source smoke test.
    critical_failure = False

    try:
        health_status["build"] = load_build_identity().as_dict()
    except BuildIdentityMissing as exc:
        health_status["status"] = "unhealthy"
        health_status["build"] = {"error": "missing", "detail": str(exc)}
        reasons.append("build")

    checks = {}

    # 1. Environment validation
    try:
        env_issues = []
        if not _settings.database_url:
            env_issues.append("DATABASE_URL missing")
        if not _settings.auth_disabled and (not _settings.jwt_secret or len(_settings.jwt_secret) < 16):
            env_issues.append("JWT_SECRET invalid")

        checks["environment"] = {
            "status": "pass" if not env_issues else "fail",
            "issues": env_issues,
            "database_configured": bool(_settings.database_url),
            "auth_enabled": not _settings.auth_disabled,
        }
        if env_issues:
            health_status["status"] = "unhealthy"
            critical_failure = True
            reasons.append("environment")
    except Exception as e:
        checks["environment"] = {"status": "fail", "error": str(e)}
        health_status["status"] = "unhealthy"
        critical_failure = True
        reasons.append("environment")

    # 1b. LLM capability check (env-var-driven only)
    try:
        import os as _os

        from zerg.models_config import _PROVIDER_DEFAULT_API_KEY_ENVS
        from zerg.models_config import get_embedding_space_config
        from zerg.services.local_embedder import LocalEmbedderUnavailable
        from zerg.services.local_embedder import RemoteEmbedder
        from zerg.services.local_embedder import get_local_embedder

        text_provider = next(
            (provider.value for provider, env_var in _PROVIDER_DEFAULT_API_KEY_ENVS.items() if _os.getenv(env_var)),
            None,
        )
        text_avail = text_provider is not None
        embedding_cfg = get_embedding_space_config()
        emb_source: str | None = None
        try:
            embedder = get_local_embedder()
            emb_avail = embedder.check_ready() if isinstance(embedder, RemoteEmbedder) else embedder.ready
            if emb_avail:
                emb_source = "remote-embedd" if isinstance(embedder, RemoteEmbedder) else "local-onnx"
        except LocalEmbedderUnavailable:
            emb_avail = False

        checks["llm"] = {
            "status": "pass" if text_avail else "warn",
            "text_available": text_avail,
            "text_source": "environment" if text_avail else None,
            "embeddings_available": emb_avail,
            "embeddings_source": emb_source,
            "embedding_model": embedding_cfg.model,
            "embedding_dims": embedding_cfg.dims,
        }
    except Exception as e:
        checks["llm"] = {"status": "warn", "error": str(e)}

    # 1c. Durable product dependency state. This intentionally does not feed
    # /readyz: title generation can be degraded while the launch loop remains
    # healthy, but operators must still see the shared outage and its debt.
    if not _settings.testing:
        try:
            from zerg.services.catalog_read_gateway import title_dependency_health
            from zerg.services.storage_session_titles import note_relay_unconfigured_outage
            from zerg.services.storage_session_titles import title_generation_off_reason

            titles_off = title_generation_off_reason()
            title_health = title_dependency_health() if titles_off is None else None
            if title_health is not None and note_relay_unconfigured_outage(title_health):
                titles_off = title_generation_off_reason()
            if titles_off is not None:
                # No provider (or no transcript egress) is a normal state, not a
                # degraded one: titles fall back to the first prompt.
                checks["session_titles"] = {"status": "pass", "state": "off", "reason": titles_off}
            else:
                degraded = title_health.get("status") == "degraded"
                checks["session_titles"] = {
                    "status": "warn" if degraded else "pass",
                    **title_health,
                }
                if degraded:
                    reasons.append("session_titles")
                if degraded and health_status["status"] == "healthy":
                    health_status["status"] = "degraded"
                    health_status["message"] = "Session title generation dependency is degraded"
        except Exception as exc:  # catalog connectivity is graded separately below
            checks["session_titles"] = {"status": "warn", "error": type(exc).__name__}

    # 2. Database connectivity
    if not _settings.testing:
        try:
            from zerg.catalogd.client import call_catalogd_sync
            from zerg.catalogd.schema import catalogd_ping_is_compatible
            from zerg.services.catalogd_supervisor import catalogd_paths

            _database_path, catalog_socket = catalogd_paths()
            catalog_ping = call_catalogd_sync(
                catalog_socket,
                "ping.v2",
                timeout_seconds=CATALOG_HEALTH_TIMEOUT_SECONDS,
            )
            # Schema version and generation were reported here but never
            # graded, so an incompatible catalogd passed and only readyz
            # noticed. Deploy gates and QA scripts read this endpoint.
            compatible = catalogd_ping_is_compatible(catalog_ping)
            catalog_check = {
                "status": "pass" if compatible else "fail",
                "ready": catalog_ping.get("ready") is True,
                "schema_version": catalog_ping.get("schema_version"),
                "schema_generation": catalog_ping.get("schema_generation"),
                "commit_seq": catalog_ping.get("commit_seq"),
                "pid": catalog_ping.get("pid"),
                # Catalogd bounds label cardinality and timing windows; this
                # stays in the trusted detail path with the rest of checks.
                "writer_admission": catalog_ping.get("writer_admission"),
            }
            checks["catalogd"] = catalog_check
            if not compatible:
                health_status["status"] = "unhealthy"
                health_status["message"] = "Catalog service is incompatible"
                reasons.append("catalogd")
        except Exception as exc:
            checks["catalogd"] = {"status": "fail", "error": type(exc).__name__}
            health_status["status"] = "unhealthy"
            health_status["message"] = "Catalog service is unavailable"
            critical_failure = True
            reasons.append("catalogd")

        if checks["catalogd"]["status"] == "pass":
            try:
                checks["recall_projection"] = recall_projection_check(catalog_socket)
            except Exception as exc:
                checks["recall_projection"] = {"status": "warn", "error": type(exc).__name__}
            else:
                if checks["recall_projection"]["status"] != "pass":
                    reasons.append("recall_projection_stuck")
                    if health_status["status"] == "healthy":
                        health_status["status"] = "degraded"
                        health_status["message"] = "Some sessions keep failing to index for recall"

        # 2b. The read-only catalog reader serves background reads (projectors,
        # titles, render shadow, search hydration) when enabled. In compact /
        # in-process mode background reads route straight to catalogd.
        from zerg.services.catalogd_supervisor import catalog_reader_enabled
        from zerg.services.catalogd_supervisor import catalog_reader_socket_path

        if catalog_reader_enabled():
            checks["catalog_reader"] = catalog_reader_check(catalog_reader_socket_path())
            if checks["catalog_reader"]["status"] != "pass":
                reasons.append("catalog_reader")
            if checks["catalog_reader"]["status"] != "pass" and health_status["status"] == "healthy":
                health_status["status"] = "degraded"
                health_status["message"] = "Catalog reader is unavailable; background work is paused"
        else:
            checks["catalog_reader"] = {"status": "skip", "reason": "disabled"}

    checks["database"] = {"status": "pass", "connection": "catalogd"}

    # 2a. Canonical Live Store topology.
    try:
        from zerg.database import get_live_session_factory
        from zerg.services.db_diagnostics import collect_sqlite_store_stats

        diagnostics_db = None
        if _settings.testing:
            factory = get_live_session_factory()
            diagnostics_db = factory() if factory is not None else None
        try:
            live_store = collect_sqlite_store_stats(
                _settings.live_database_url,
                archive_database_url=_settings.database_url,
                db=diagnostics_db,
            )
        finally:
            if diagnostics_db is not None:
                diagnostics_db.close()

        live_status = live_store.get("status")
        live_warnings = live_store.get("warnings") or []
        outbox = live_store.get("live_archive_outbox") or {}
        outbox_warn = False
        outbox_reason = None
        if outbox.get("checked") and outbox.get("table_exists"):
            failed_count = outbox.get("failed_count") or 0
            oldest_pending = outbox.get("oldest_pending_created_at")
            if failed_count > 0:
                outbox_warn = True
                outbox_reason = "live_archive_outbox_failures"
            elif oldest_pending is not None:
                try:
                    from datetime import datetime as _dt
                    from datetime import timedelta as _td
                    from datetime import timezone as _tz

                    oldest = _dt.fromisoformat(oldest_pending)
                    if oldest.tzinfo is None:
                        oldest = oldest.replace(tzinfo=_tz.utc)
                    if (_dt.now(_tz.utc) - oldest) > _td(minutes=10):
                        outbox_warn = True
                        outbox_reason = "live_archive_outbox_lagging"
                except (ValueError, TypeError):
                    pass
        receipts = live_store.get("live_input_receipts") or {}
        receipts_warn = False
        receipts_reason = None
        if receipts.get("checked") and receipts.get("table_exists"):
            if int(receipts.get("failed_count") or 0) > 0:
                receipts_warn = True
                receipts_reason = "live_input_receipt_failures"
            elif int(receipts.get("delivering_old_count") or 0) > 0:
                receipts_warn = True
                receipts_reason = "live_input_receipts_stuck_delivering"
            elif int(receipts.get("missing_projection_old_count") or 0) > 0:
                receipts_warn = True
                receipts_reason = "live_input_receipts_projection_lag"
        live_is_warn = live_status == "unsupported" or live_warnings or outbox_warn or receipts_warn
        checks["live_store"] = {
            **live_store,
            "status": "warn" if live_is_warn else "pass",
            "store_status": live_status,
            "outbox_warn_reason": outbox_reason,
            "input_receipts_warn_reason": receipts_reason,
        }
        if outbox_warn and outbox_reason:
            checks["live_store"]["outbox_warn_reason"] = outbox_reason
    except Exception as e:
        checks["live_store"] = {"status": "warn", "error": str(e)}

    # 2b. Request DB pool pressure. This is intentionally passive telemetry:
    # it reads SQLAlchemy pool counters without checking out another connection.
    try:
        from zerg.database import get_live_engine
        from zerg.database import get_pool_status

        pool_status = get_pool_status(get_live_engine())
        if pool_status is None:
            checks["db_pool"] = {"status": "skip", "reason": "engine unavailable"}
        else:
            checks["db_pool"] = {
                "status": "warn" if pool_status.get("saturated") else "pass",
                **pool_status,
            }
    except Exception as e:
        checks["db_pool"] = {"status": "warn", "error": str(e)}

    # 3. Full-text search readiness is searchd's, not this process's.
    checks["fts5"] = {"status": "skip", "reason": "searchd_owned"}

    # 5. Email config status (do not leak configured addresses to untrusted callers)
    try:
        from zerg.shared.email import resolve_email_config

        email_cfg = resolve_email_config()
        email_configured = bool(
            all(
                (
                    email_cfg.get("AWS_SES_ACCESS_KEY_ID"),
                    email_cfg.get("AWS_SES_SECRET_ACCESS_KEY"),
                    email_cfg.get("FROM_EMAIL"),
                    email_cfg.get("NOTIFY_EMAIL"),
                )
            )
        )
        checks["email"] = {
            "status": "pass" if email_configured else "warn",
            "configured": email_configured,
            "from_email": (email_cfg.get("FROM_EMAIL") if email_configured else None) if trusted else None,
            "notify_email": (email_cfg.get("NOTIFY_EMAIL") if email_configured else None) if trusted else None,
        }
    except Exception as e:
        checks["email"] = {"status": "warn", "error": str(e) if trusted else "unavailable"}

    # 6. Migration status (log contents are operator-only)
    migration_log_file = Path("/app/static/migration.log")
    migration_status = {"log_exists": migration_log_file.exists(), "log_content": None}

    if migration_log_file.exists() and trusted:
        try:
            with open(migration_log_file, "r") as f:
                migration_status["log_content"] = f.read()
        except Exception as e:
            migration_status["log_error"] = str(e)

    checks["migration"] = migration_status

    # 7. Write serializer metrics. catalogd owns every write lane now, so the
    # in-process serializers report retired rather than a live measurement.
    checks["write_serializer"] = {"status": "retired"}
    checks["live_write_serializer"] = {"status": "retired", "owner": "catalogd"}

    # 8/9. Projection and enrichment catch-up lag are catalogd projector work.
    checks["session_projection_lag"] = {"status": "skip", "reason": "storage_v2_projectors"}
    checks["session_enrichment_lag"] = {"status": "skip", "reason": "storage_v2_projectors"}

    # 10. SQLite WAL pressure: phase 1 instrumentation. WAL bytes is the cheapest
    # leading indicator of write-side backpressure; the engine's adaptive
    # controller (phase 2) reads this to back off when pressure climbs.
    try:
        from zerg.database import get_live_wal_bytes
        from zerg.database import get_wal_bytes
        from zerg.database import get_wal_checkpoint_metrics

        wal_bytes = get_wal_bytes()
        live_wal_bytes = get_live_wal_bytes()
        checkpoint_metrics = get_wal_checkpoint_metrics()
        wal_check = _archive_wal_pressure_payload(wal_bytes)
        if live_wal_bytes is not None:
            wal_check["live_wal_bytes"] = live_wal_bytes
        if checkpoint_metrics:
            wal_check["checkpoints"] = checkpoint_metrics
        checks["sqlite_wal"] = wal_check
        if wal_check.get("shed"):
            reasons.append("sqlite_wal")
        if wal_check.get("shed") and health_status.get("status") == "healthy":
            health_status["status"] = "degraded"
            health_status["message"] = "Archive WAL pressure is shedding archive ingest; live lane may remain available"
    except Exception as e:
        checks["sqlite_wal"] = {"status": "warn", "error": str(e)}

    health_status["checks"] = checks
    if health_status["status"] != "healthy":
        health_status["reasons"] = reasons

    # Public build identity verifies rollouts; the runtime epoch/admission state
    # lets Machine Agents distinguish a planned update from an outage.
    # Everything genuinely sensitive — DB
    # path, email addresses, migration log, env specifics, per-check internals —
    # stays behind the trust gate.
    if not trusted:
        minimal = {
            "status": health_status["status"],
            "message": "Longhouse API is running" if health_status["status"] == "healthy" else "degraded",
        }
        if "reasons" in health_status:
            minimal["reasons"] = health_status["reasons"]
        if "build" in health_status:
            minimal["build"] = health_status["build"]
        if "runtime" in health_status:
            minimal["runtime"] = health_status["runtime"]
        minimal["frontend_assets"] = health_status["frontend_assets"]
        health_status = minimal

    # Return 503 only on a critical infra failure (db/fts5/environment/
    # single-tenant) so monitors treat a genuinely-down service as down, while a
    # non-critical "unhealthy" (e.g. missing build identity in source installs)
    # still returns 200 and keeps the README smoke test passing.
    if critical_failure:
        return JSONResponse(status_code=503, content=health_status)
    return health_status
