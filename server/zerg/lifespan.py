"""Application lifespan (startup/shutdown) management.

Extracted from main.py — keeps the app factory lean.
"""

import asyncio
import logging
import os
import time
from contextlib import asynccontextmanager
from contextlib import contextmanager

from fastapi import FastAPI

from zerg.config import get_settings
from zerg.database import initialize_live_database
from zerg.database import live_store_configured
from zerg.database import refresh_database_settings_from_env

_settings = get_settings()
logger = logging.getLogger(__name__)


def _start_local_embedding_projector(app: FastAPI) -> None:
    """Start projection without provisioning the model during startup.

    ``LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED=1`` leaves the lane off. A host that
    exists to carry live sessions for a test has no use for recall, and the lane
    costs it a 600 MB model download, about 0.9 GiB of memory and four inference
    threads from the moment its first session arrives.
    """

    if os.getenv("LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED", "").strip().lower() in {"1", "true", "yes", "on"}:
        app.state.embeddings_v2_projector_started = False
        logger.info("Embeddings-v2 projector is off: LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED is set")
        return
    try:
        from zerg.services.embeddings_v2_projector import start_embeddings_v2_projector

        app.state.embeddings_v2_projector_started = start_embeddings_v2_projector()
        if not app.state.embeddings_v2_projector_started:
            logger.warning("Embeddings-v2 projector is degraded; hot Runtime Host readiness is unaffected")
        from zerg.services.local_embedder import configured_remote_embedder_url
        from zerg.services.local_embedder import request_local_embedder_initialization

        # A shared daemon costs one health check to connect, so connect now. Left
        # to the first query, that query's dense lane failed "not loaded" on
        # every restart (david010, 2026-12-08). A local model still loads on
        # first use: it is a 600 MB download.
        if configured_remote_embedder_url():
            request_local_embedder_initialization()
    except Exception:
        app.state.embeddings_v2_projector_started = False
        logger.exception("Failed to start embeddings-v2 projector (non-fatal)")


async def _stop_storage_title_services(app: FastAPI) -> None:
    task = getattr(app.state, "storage_title_reconciler_task", None)
    if task is not None:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
        app.state.storage_title_reconciler_task = None
    from zerg.services.storage_session_titles import stop_storage_title_workers

    await stop_storage_title_workers()


@contextmanager
def _timed_startup_step(name: str):
    started = time.monotonic()
    logger.info("Startup step starting: %s", name)
    try:
        yield
    finally:
        elapsed_ms = (time.monotonic() - started) * 1000
        logger.info("Startup step complete: %s elapsed_ms=%.1f", name, elapsed_ms)


async def _start_object_worker_pools() -> list[BaseException | None]:
    """Spawn one worker per raw and render lane; returns each pool's error or None.

    Safe to call twice: a lane whose worker is up answers the second ping at once.
    """
    from zerg.services.raw_object_workers import get_raw_object_worker_pool
    from zerg.services.render_object_workers import get_render_object_worker_pool

    return list(
        await asyncio.gather(
            get_raw_object_worker_pool().start(),
            get_render_object_worker_pool().start(),
            return_exceptions=True,
        )
    )


async def _start_storage_lanes(app: FastAPI) -> None:
    with _timed_startup_step("storage_v2_workers"):
        results = await _start_object_worker_pools()
        worker_errors = [result for result in results if isinstance(result, Exception)]
        if worker_errors:
            app.state.storage_v2_workers_started = False
            for error in worker_errors:
                logger.error(
                    "Storage-v2 worker startup failed (non-fatal): %s",
                    error,
                    exc_info=(type(error), error, error.__traceback__),
                )
        else:
            app.state.storage_v2_workers_started = True
            logger.info("Storage-v2 live and repair worker lanes are ready")

    try:
        from zerg.services.render_shadow import start_render_shadow

        app.state.render_shadow_started = start_render_shadow()
    except Exception:
        app.state.render_shadow_started = False
        logger.exception("Failed to start render shadow (non-fatal)")


async def _start_searchd(app: FastAPI) -> None:
    with _timed_startup_step("searchd_supervisor"):
        try:
            from zerg.services.searchd_supervisor import start_searchd_supervisor

            app.state.searchd_ping = await start_searchd_supervisor()
            if app.state.searchd_ping is None:
                logger.info("searchd is not ready yet and keeps starting in the background; hot Runtime Host readiness is unaffected")
        except Exception:  # search is derived and never gates the launch loop
            app.state.searchd_ping = None
            logger.exception("Failed to start searchd supervisor (non-fatal)")


async def _start_non_gating_runtime_services(app: FastAPI) -> None:
    """Start derived search and storage lanes without making readiness wait for them."""
    # Side by side: live envelopes host-render without waiting behind searchd
    # startup, and search comes back without waiting behind worker pool spawn
    # (3.4 s on a large tenant).
    await asyncio.gather(_start_storage_lanes(app), _start_searchd(app))

    try:
        from zerg.services.semantic_v2_projector import start_semantic_v2_projector

        app.state.semantic_v2_projector_started = start_semantic_v2_projector()
        if not app.state.semantic_v2_projector_started:
            logger.warning("Semantic-v2 projector is degraded; hot Runtime Host readiness is unaffected")
    except Exception:
        app.state.semantic_v2_projector_started = False
        logger.exception("Failed to start semantic-v2 projector (non-fatal)")
    try:
        from zerg.services.search_v2_projector import start_search_v2_projector

        app.state.search_v2_projector_started = start_search_v2_projector()
        if not app.state.search_v2_projector_started:
            logger.warning("Search-v2 projector is degraded; hot Runtime Host readiness is unaffected")
    except Exception:
        app.state.search_v2_projector_started = False
        logger.exception("Failed to start search-v2 projector (non-fatal)")
    _start_local_embedding_projector(app)
    try:
        from zerg.services.storage_telemetry_snapshot import run_storage_telemetry_refresh_loop

        app.state.storage_telemetry_task = asyncio.create_task(run_storage_telemetry_refresh_loop())
        logger.info("Storage telemetry refresh loop started")
    except Exception:
        logger.exception("Failed to start storage telemetry refresh loop (non-fatal)")
    try:
        from zerg.services.event_loop_lag import run_event_loop_lag_sampler
        from zerg.speed.ledger import run_speed_ledger_loop
        from zerg.speed.ledger import start_speed_ledger

        app.state.event_loop_lag_task = asyncio.create_task(run_event_loop_lag_sampler(), name="event-loop-lag")
        scraper = start_speed_ledger()
        if scraper is not None:
            app.state.speed_ledger_task = asyncio.create_task(run_speed_ledger_loop(scraper), name="speed-ledger")
            logger.info("Speed ledger started")
    except Exception:
        logger.exception("Failed to start speed ledger (non-fatal)")


async def _timed_shutdown_step(name: str, operation) -> None:
    started = time.monotonic()
    logger.info("Shutdown step starting: %s", name)
    try:
        await operation()
    except Exception:
        logger.exception("Shutdown step failed: %s", name)
    finally:
        logger.info("Shutdown step complete: %s elapsed_ms=%.1f", name, (time.monotonic() - started) * 1000)


def _enforce_single_tenant_startup(app: FastAPI) -> None:
    """Validate and bootstrap the single-tenant owner or fail fast."""
    if not _settings.single_tenant or _settings.testing:
        return

    from zerg.services.single_tenant import OSS_DEFAULT_EMAIL
    from zerg.services.single_tenant import SingleTenantViolation
    from zerg.services.single_tenant import get_owner_email
    from zerg.services.single_tenant import validate_single_tenant_config

    config_error = validate_single_tenant_config()
    if config_error:
        app.state.single_tenant_violation = config_error
        logger.error("Single-tenant config error: %s", config_error)
        raise RuntimeError(config_error)

    try:
        from zerg.catalogd.client import CatalogRemoteError
        from zerg.catalogd.client import call_catalogd_sync
        from zerg.services.catalogd_supervisor import catalogd_paths

        owner_email = get_owner_email()
        provider = "local" if owner_email in {OSS_DEFAULT_EMAIL, "owner@longhouse.local"} else "google"
        provider_user_id = "local-user-1" if owner_email == OSS_DEFAULT_EMAIL else None
        _database_path, socket_path = catalogd_paths()
        try:
            call_catalogd_sync(
                socket_path,
                "auth.single_tenant.ensure.v2",
                params={
                    "email": owner_email,
                    "provider": provider,
                    "provider_user_id": provider_user_id,
                },
                timeout_seconds=1.0,
            )
        except CatalogRemoteError as exc:
            reason = (exc.details or {}).get("reason") if isinstance(exc.details, dict) else None
            raise SingleTenantViolation(f"Single-tenant violation: {reason or exc.code}") from exc
        return
    except SingleTenantViolation as exc:
        app.state.single_tenant_violation = str(exc)
        logger.error(str(exc))
        raise
    except Exception as exc:
        message = f"Bootstrap failed: {exc}"
        app.state.single_tenant_violation = message
        logger.error("Single-tenant bootstrap failed: %s", exc)
        raise RuntimeError(message) from exc


def _validate_models_config_startup() -> None:
    """Validate configured providers at boot.

    Three cases:
      - testing / llm_disabled / demo_mode: skip silently (operator opted out).
      - No LLM keys at all (`llm_available=False`): true first-run. Emit a
        prominent banner naming the degraded capabilities and how to enable
        them, then boot. This preserves the "UI boots without API keys"
        contract documented on Settings.llm_available.
      - Some keys configured (`llm_available=True`) but a specific declared
        provider is missing its key: hard-fail with the actionable error from
        models_config so operators catch misconfiguration immediately.
    """
    if _settings.testing or _settings.llm_disabled or _settings.demo_mode:
        return

    from zerg.models_config import iter_required_provider_keys
    from zerg.models_config import validate_startup_config

    if not _settings.llm_available:
        missing_scopes = sorted({scope for _env, scope, _model, _provider in iter_required_provider_keys()})
        scope_lines = "\n".join(f"      - {scope}" for scope in missing_scopes) or "      - (none declared)"
        banner = (
            "\n"
            "================================================================\n"
            "  Longhouse is running in LIMITED MODE (no LLM provider keys)\n"
            "\n"
            "  Disabled until you configure a provider key:\n"
            f"{scope_lines}\n"
            "\n"
            "  To enable: set one of OPENROUTER_API_KEY, OPENAI_API_KEY,\n"
            "    GROQ_API_KEY, XAI_API_KEY (matching config/models.json).\n"
            "  To suppress this banner: set LLM_DISABLED=1\n"
            "================================================================"
        )
        logger.warning(banner)
        return

    validate_startup_config()
    for env_var, scope, model_id, provider in iter_required_provider_keys():
        logger.info(
            "Models config OK: %s -> provider=%s model=%s key_env=%s",
            scope,
            provider,
            model_id,
            env_var,
        )


@asynccontextmanager
async def lifespan(app: FastAPI):
    """Handle application startup and shutdown lifecycle."""
    global _settings
    _settings = get_settings()
    refresh_database_settings_from_env()
    startup_started = time.monotonic()
    # Browser E2E runs with testing settings but owns a real catalogd,
    # storage workers and search lanes.
    owns_test_catalog = _settings.testing and _settings.environment == "test:e2e"
    await _start_runtime_services(app, startup_started, owns_test_catalog=owns_test_catalog)

    yield  # Application is running

    shutdown_started = time.monotonic()
    await _stop_runtime_services(app, shutdown_started, owns_test_catalog=owns_test_catalog)


async def _start_runtime_services(
    app: FastAPI,
    startup_started: float,
    *,
    owns_test_catalog: bool,
) -> None:
    try:
        logger.info("Storage-v2 mode: retired cold database is not initialized or mounted")
        if not _settings.testing:
            with _timed_startup_step("catalogd_supervisor"):
                from zerg.services.catalogd_supervisor import start_catalogd_supervisor

                app.state.catalogd_ping = await start_catalogd_supervisor()
            logger.info("Live catalog schema is owned by catalogd")
            await _start_non_gating_runtime_services(app)
        elif owns_test_catalog:
            # The browser E2E runtime needs the real catalog owner, storage and
            # search lanes, but none of the unrelated production projectors.
            with _timed_startup_step("catalogd_supervisor"):
                from zerg.services.catalogd_supervisor import start_catalogd_supervisor

                app.state.catalogd_ping = await start_catalogd_supervisor()
            with _timed_startup_step("storage_v2_workers"):
                from zerg.services.raw_object_workers import get_raw_object_worker_pool
                from zerg.services.render_object_workers import get_render_object_worker_pool

                await asyncio.gather(
                    get_raw_object_worker_pool().start(),
                    get_render_object_worker_pool().start(),
                )
            with _timed_startup_step("searchd_supervisor"):
                from zerg.services.searchd_supervisor import start_searchd_supervisor

                app.state.searchd_ping = await start_searchd_supervisor()
            from zerg.services.search_v2_projector import start_search_v2_projector
            from zerg.services.semantic_v2_projector import start_semantic_v2_projector

            app.state.semantic_v2_projector_started = start_semantic_v2_projector()
            app.state.search_v2_projector_started = start_search_v2_projector()
            logger.info("Browser E2E catalog, storage, and search lanes are ready")
        elif live_store_configured():
            with _timed_startup_step("initialize_live_database"):
                initialize_live_database()

        logger.info("Catalog services initialized")

        with _timed_startup_step("single_tenant_startup"):
            _enforce_single_tenant_startup(app)

        with _timed_startup_step("models_config_validation"):
            _validate_models_config_startup()

        async def start_background_loops() -> None:
            if not _settings.testing:
                try:
                    from zerg.services.live_control_catalog import run_live_catalog_input_recovery_loop

                    app.state.live_catalog_input_recovery_task = asyncio.create_task(run_live_catalog_input_recovery_loop())
                    logger.info("Live catalog input recovery loop started")
                except Exception:
                    logger.exception("Failed to start live catalog input recovery loop")
                # Machine-control lease expiry is catalogd's job (checkpoint loop).
                # The old API-side reaper called get_live_write_serializer(), which
                # is intentionally never configured on the catalog lane.

            # The browser E2E runtime runs the real title worker too.
            if not _settings.testing or owns_test_catalog:
                try:
                    from zerg.services.storage_session_titles import run_storage_title_reconciler

                    app.state.storage_title_reconciler_task = asyncio.create_task(run_storage_title_reconciler())
                    logger.info("Storage-v2 AI title reconciler started")
                except Exception:
                    logger.exception("Failed to start storage-v2 AI title reconciler")

            if not _settings.testing and live_store_configured():
                try:
                    from zerg.services.render_reclaim import run_render_reclaim_loop

                    app.state.render_reclaim_task = asyncio.create_task(run_render_reclaim_loop(), name="render-reclaim")
                    logger.info("Render reclaim loop started")
                except Exception:
                    logger.exception("Failed to start render reclaim loop")
                try:
                    from zerg.services.io_ledger import run_io_ledger_loop

                    app.state.io_ledger_task = asyncio.create_task(run_io_ledger_loop(), name="io-ledger")
                except Exception:
                    logger.exception("Failed to start io ledger loop")

            # WAL checkpoints
            if not _settings.testing:
                try:
                    from zerg.database import start_wal_checkpoint_loop

                    await start_wal_checkpoint_loop()
                    logger.info("WAL checkpoint loop started")
                except Exception as e:
                    logger.warning("Startup: WAL checkpoint loop failed (non-fatal): %s", e)

        await start_background_loops()

        elapsed_ms = (time.monotonic() - startup_started) * 1000
        logger.info("Application startup complete elapsed_ms=%.1f", elapsed_ms)
    except Exception as e:
        logger.error(f"Error during startup: {e}")
        if not _settings.testing or owns_test_catalog:
            await _stop_storage_title_services(app)
            telemetry_task = getattr(app.state, "storage_telemetry_task", None)
            if telemetry_task is not None:
                telemetry_task.cancel()
                await asyncio.gather(telemetry_task, return_exceptions=True)
            try:
                from zerg.services.render_shadow import stop_render_shadow

                await stop_render_shadow()
            except Exception:  # noqa: BLE001
                logger.exception("Failed to stop render shadow")
            try:
                from zerg.services.semantic_v2_projector import stop_semantic_v2_projector

                await stop_semantic_v2_projector()
            except Exception:  # noqa: BLE001
                logger.exception("Failed to stop semantic-v2 projector")
            try:
                from zerg.services.search_v2_projector import stop_search_v2_projector

                await stop_search_v2_projector()
            except Exception:  # noqa: BLE001
                logger.exception("Failed to stop search-v2 projector")
            try:
                from zerg.services.embeddings_v2_projector import stop_embeddings_v2_projector

                await stop_embeddings_v2_projector()
            except Exception:  # noqa: BLE001
                logger.exception("Failed to stop embeddings-v2 projector")
            finally:
                from zerg.services.local_embedder import stop_local_embedder_initialization

                await stop_local_embedder_initialization()
            try:
                from zerg.services.raw_object_workers import close_raw_object_worker_pool
                from zerg.services.render_object_workers import close_render_object_worker_pool

                await asyncio.gather(
                    close_raw_object_worker_pool(),
                    close_render_object_worker_pool(),
                )
            except Exception:
                logger.exception("Failed to stop storage-v2 workers after startup failure")
            try:
                from zerg.services.searchd_supervisor import stop_searchd_supervisor

                await stop_searchd_supervisor()
            except Exception:
                logger.exception("Failed to stop searchd after startup failure")
            try:
                from zerg.services.catalogd_supervisor import stop_catalogd_supervisor

                await stop_catalogd_supervisor()
            except Exception:
                logger.exception("Failed to stop catalogd after startup failure")
        raise


async def _stop_runtime_services(app: FastAPI, shutdown_started: float, *, owns_test_catalog: bool) -> None:
    try:

        async def stop_wal_checkpoints() -> None:
            from zerg.database import stop_wal_checkpoint_loop

            await stop_wal_checkpoint_loop()

        async def stop_websocket_topic_manager() -> None:
            from zerg.websocket.manager import topic_manager

            await topic_manager.shutdown()

        async def stop_storage_title() -> None:
            await _stop_storage_title_services(app)

        async def stop_storage_telemetry() -> None:
            task = getattr(app.state, "storage_telemetry_task", None)
            if task is not None:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)

        async def stop_speed_ledger() -> None:
            from zerg.speed.ledger import stop_speed_ledger as stop_ledger

            tasks = [getattr(app.state, name, None) for name in ("speed_ledger_task", "event_loop_lag_task")]
            for task in tasks:
                if task is not None:
                    task.cancel()
            await asyncio.gather(*(task for task in tasks if task is not None), return_exceptions=True)
            # The final flush keeps the minute in progress.
            await asyncio.to_thread(stop_ledger)

        async def stop_render_shadow_sweep() -> None:
            from zerg.services.render_shadow import stop_render_shadow

            await stop_render_shadow()

        async def stop_semantic_projector() -> None:
            from zerg.services.semantic_v2_projector import stop_semantic_v2_projector

            await stop_semantic_v2_projector()

        async def stop_search_projector() -> None:
            from zerg.services.search_v2_projector import stop_search_v2_projector

            await stop_search_v2_projector()

        async def stop_embedding_projector() -> None:
            try:
                from zerg.services.embeddings_v2_projector import stop_embeddings_v2_projector

                await stop_embeddings_v2_projector()
            finally:
                from zerg.services.local_embedder import stop_local_embedder_initialization

                await stop_local_embedder_initialization()

        async def stop_storage_workers() -> None:
            from zerg.services.raw_object_workers import close_raw_object_worker_pool
            from zerg.services.render_object_workers import close_render_object_worker_pool

            results = await asyncio.gather(
                close_raw_object_worker_pool(),
                close_render_object_worker_pool(),
                return_exceptions=True,
            )
            for error in results:
                if isinstance(error, Exception):
                    logger.error("Storage worker shutdown failed: %s", error)

        async def stop_searchd() -> None:
            from zerg.services.searchd_supervisor import stop_searchd_supervisor

            await stop_searchd_supervisor()

        async def stop_catalogd() -> None:
            from zerg.services.catalogd_supervisor import stop_catalogd_supervisor

            await stop_catalogd_supervisor()

        if not _settings.testing:
            await _timed_shutdown_step("wal_checkpoint_loop", stop_wal_checkpoints)
        await _timed_shutdown_step("websocket_topic_manager", stop_websocket_topic_manager)
        if not _settings.testing or owns_test_catalog:
            await _timed_shutdown_step("storage_title_services", stop_storage_title)
            await _timed_shutdown_step("storage_telemetry", stop_storage_telemetry)
            await _timed_shutdown_step("speed_ledger", stop_speed_ledger)
            await _timed_shutdown_step("render_shadow", stop_render_shadow_sweep)
            await _timed_shutdown_step("semantic_v2_projector", stop_semantic_projector)
            await _timed_shutdown_step("search_v2_projector", stop_search_projector)
            await _timed_shutdown_step("embeddings_v2_projector", stop_embedding_projector)
            await _timed_shutdown_step("storage_v2_workers", stop_storage_workers)
            await _timed_shutdown_step("searchd_supervisor", stop_searchd)
            await _timed_shutdown_step("catalogd_supervisor", stop_catalogd)
        logger.info("Background services stopped elapsed_ms=%.1f", (time.monotonic() - shutdown_started) * 1000)
    except Exception as e:
        logger.error(f"Error during shutdown: {e}")
