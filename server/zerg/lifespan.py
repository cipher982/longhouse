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

    Safe to call twice: a lane whose worker is up answers the second ping at
    once, so a warm candidate that already spawned them before its permit pays
    only the round trip after reopen.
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


# A warm candidate spawns its object workers before announcing warm. The spawn
# is interpreter boot and imports, a few seconds on a loaded host; past this the
# candidate announces warm anyway and the spawn finishes in the background.
_WARM_OBJECT_WORKERS_WAIT_SECONDS = 30.0


async def _prestart_object_workers_for_handoff(app: FastAPI) -> None:
    """Warm candidate: spawn the object workers while the predecessor serves.

    The cutover probe's transcript read is the first user-lane render read in
    the process, and a ``spawn`` worker took 1.5-2 s to come up inside the
    closed-writes window (david010, every probe 2.0-3.4 s). The workers read
    and seal immutable objects only when asked, so spawning them early touches
    no tenant data. Their background loops still start after reopen.
    """
    task = asyncio.create_task(_start_object_worker_pools(), name="object-workers-prestart")
    app.state.object_workers_prestart_task = task
    with _timed_startup_step("catalog_handoff_object_workers"):
        done, _pending = await asyncio.wait({task}, timeout=_WARM_OBJECT_WORKERS_WAIT_SECONDS)
    if not done:
        logger.warning("Object workers still spawning after %.0fs; announcing warm anyway", _WARM_OBJECT_WORKERS_WAIT_SECONDS)
        return
    for error in task.result():
        if isinstance(error, Exception):
            # Not fatal: storage lane startup after reopen tries again and reports.
            logger.warning("Object worker prestart failed: %s", error)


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
    # Side by side: live envelopes arriving right after warm-handoff reopen
    # host-render without waiting behind searchd startup, and search comes back
    # without waiting behind worker pool spawn (3.4 s on a large tenant).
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
        from zerg.services.transcript_materializer import start_transcript_materializer

        app.state.transcript_materializer_started = start_transcript_materializer()
    except Exception:
        app.state.transcript_materializer_started = False
        logger.exception("Failed to start the transcript materializer (non-fatal)")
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
    handoff = None
    if not _settings.testing:
        from zerg.services.catalog_handoff import catalog_handoff
        from zerg.services.event_loop_lag import start_deploy_window_monitor
        from zerg.services.runtime_admission import runtime_admission

        pending_runtime = runtime_admission()
        if pending_runtime.admission != "open":
            app.state.deploy_window_loop_lag_task = start_deploy_window_monitor(lambda: pending_runtime.admission == "open")
        handoff = catalog_handoff()
    if handoff is not None:
        # Warm candidate: boot and imports are done. catalogd is spawned now and
        # waits on its own for the permit and the predecessor's lock, so its
        # interpreter boot is outside the closed-writes window too. HTTP binds
        # only after the permit (the predecessor has drained).
        from zerg.services.catalogd_supervisor import start_catalogd_supervisor

        app.state.catalogd_start_task = asyncio.create_task(
            start_catalogd_supervisor(handoff=True, readiness_timeout_seconds=max(1.0, handoff.remaining_seconds())),
            name="catalogd-handoff-start",
        )
        # Imports run in a thread while the loop runs the supervisor (which
        # spawns catalogd and its gated reader) and spawns the object workers.
        await asyncio.gather(
            asyncio.to_thread(_preload_catalog_dependent_modules),
            _prestart_object_workers_for_handoff(app),
        )
        # Pay for the first full collection of the import-time heap now, and
        # keep those objects out of later ones: every canary cutover showed a
        # 250-460 ms event-loop stall just after the catalog opened, while the
        # deployer's readiness request waited on it.
        import gc

        with _timed_startup_step("catalog_handoff_gc_freeze"):
            gc.collect()
            gc.freeze()
        with _timed_startup_step("catalog_handoff_permit"):
            await handoff.wait_for_permit()
        app.state.catalog_handoff_task = asyncio.create_task(
            _complete_catalog_handoff(app, handoff, startup_started),
            name="catalog-handoff",
        )
    else:
        await _start_runtime_services(app, startup_started, owns_test_catalog=owns_test_catalog)

    yield  # Application is running

    shutdown_started = time.monotonic()
    app.state.runtime_shutdown_started = True
    await _stop_runtime_services(app, shutdown_started, owns_test_catalog=owns_test_catalog)


async def _complete_catalog_handoff(app: FastAPI, handoff, startup_started: float) -> None:
    """Announce the bound port, wait for this process's catalogd, then start as usual."""
    import os

    try:
        await handoff.announce_bound(int(os.getenv("LONGHOUSE_RUNTIME_PORT", "8000")))
        with _timed_startup_step("catalog_handoff_catalogd"):
            catalogd_ping = await app.state.catalogd_start_task
        handoff.timings["catalogd_ready"] = round((time.monotonic() - handoff._started) * 1000, 1)
        await _start_runtime_services(
            app,
            startup_started,
            owns_test_catalog=False,
            catalogd_ping=catalogd_ping,
            defer_background_loops=True,
        )
    except asyncio.CancelledError:
        raise
    except Exception as exc:  # the deployer reads this through readiness
        handoff.mark_failed(f"{type(exc).__name__}: {exc}")
        # A failed candidate must not keep a pre-spawned catalogd that could
        # still take the lock behind its 503s.
        start_task = getattr(app.state, "catalogd_start_task", None)
        if start_task is not None and not start_task.done():
            start_task.cancel()
            await asyncio.gather(start_task, return_exceptions=True)
        from zerg.services.catalogd_supervisor import stop_catalogd_supervisor

        await stop_catalogd_supervisor()
        return
    handoff.mark_ready()


# Modules the catalog-dependent startup imports. A warm candidate imports them
# before the permit, so first-import time does not stall the loop in the window.
_CATALOG_DEPENDENT_MODULES = (
    "zerg.routers.internal_deployments",
    "zerg.services.live_control_catalog",
    "zerg.services.storage_session_titles",
    "zerg.services.single_tenant",
    "zerg.models_config",
    "zerg.services.searchd_supervisor",
    "zerg.services.raw_object_workers",
    "zerg.services.render_object_workers",
    "zerg.services.render_shadow",
    "zerg.services.host_render",
    "zerg.services.semantic_v2_projector",
    "zerg.services.search_v2_projector",
    "zerg.services.embeddings_v2_projector",
    "zerg.services.storage_telemetry_snapshot",
)


def _preload_catalog_dependent_modules() -> None:
    import importlib

    with _timed_startup_step("catalog_handoff_preload"):
        for name in _CATALOG_DEPENDENT_MODULES:
            try:
                importlib.import_module(name)
            except Exception:  # the real startup step reports it
                logger.warning("Could not preload %s", name, exc_info=True)


async def _start_runtime_services(
    app: FastAPI,
    startup_started: float,
    *,
    owns_test_catalog: bool,
    catalogd_ping: dict | None = None,
    defer_background_loops: bool = False,
) -> None:
    try:
        logger.info("Storage-v2 mode: retired cold database is not initialized or mounted")
        if not _settings.testing:
            if catalogd_ping is not None:
                app.state.catalogd_ping = catalogd_ping
            else:
                with _timed_startup_step("catalogd_supervisor"):
                    from zerg.services.catalogd_supervisor import start_catalogd_supervisor

                    app.state.catalogd_ping = await start_catalogd_supervisor()
            try:
                from zerg.routers.internal_deployments import recover_runtime_startup

                app.state.runtime_activation = await recover_runtime_startup()
            except Exception:
                # Missing or unavailable activation evidence must leave the
                # runtime closed; it must not prevent read-only startup.
                logger.exception("Failed to recover runtime activation")
            logger.info("Live catalog schema is owned by catalogd")
            from zerg.services.runtime_admission import runtime_admission

            runtime = runtime_admission()
            if runtime.admission != "open":

                async def start_non_gating_services_after_reopen() -> None:
                    await runtime.wait_until_initial_open()
                    if getattr(app.state, "runtime_shutdown_started", False):
                        return
                    await _start_non_gating_runtime_services(app)

                app.state.deferred_non_gating_startup_task = asyncio.create_task(
                    start_non_gating_services_after_reopen(),
                    name="runtime-post-reopen-startup",
                )
                logger.info("Deferred derived search and storage worker startup until runtime reopen")
            else:
                await _start_non_gating_runtime_services(app)
        elif owns_test_catalog:
            # The browser E2E runtime needs the real catalog owner, storage and
            # search lanes, but none of the unrelated production projectors.
            with _timed_startup_step("catalogd_supervisor"):
                from zerg.services.catalogd_supervisor import start_catalogd_supervisor

                app.state.catalogd_ping = await start_catalogd_supervisor()
            try:
                from zerg.routers.internal_deployments import recover_runtime_startup

                app.state.runtime_activation = await recover_runtime_startup()
            except Exception:
                logger.exception("Failed to recover runtime activation")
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
            from zerg.services.transcript_materializer import start_transcript_materializer

            app.state.semantic_v2_projector_started = start_semantic_v2_projector()
            app.state.search_v2_projector_started = start_search_v2_projector()
            app.state.transcript_materializer_started = start_transcript_materializer(backfill=False)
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

        if defer_background_loops:
            # A warm candidate's first iterations of these loops held its event
            # loop for about a second right after the catalog opened, exactly
            # when readiness, the probe and reopen arrive. None of them is
            # needed before reopen, so they start then, like the non-gating
            # services.
            from zerg.services.runtime_admission import runtime_admission

            async def start_background_loops_after_reopen() -> None:
                await runtime_admission().wait_until_initial_open()
                if getattr(app.state, "runtime_shutdown_started", False):
                    return
                await start_background_loops()

            app.state.deferred_background_loops_task = asyncio.create_task(
                start_background_loops_after_reopen(),
                name="runtime-post-reopen-loops",
            )
        else:
            await start_background_loops()

        elapsed_ms = (time.monotonic() - startup_started) * 1000
        logger.info("Application startup complete elapsed_ms=%.1f", elapsed_ms)
    except Exception as e:
        logger.error(f"Error during startup: {e}")
        for deferred_name in ("deferred_non_gating_startup_task", "deferred_background_loops_task"):
            deferred_task = getattr(app.state, deferred_name, None)
            if deferred_task is not None and not deferred_task.done():
                deferred_task.cancel()
                await asyncio.gather(deferred_task, return_exceptions=True)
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
                from zerg.services.transcript_materializer import stop_transcript_materializer

                await stop_transcript_materializer()
            except Exception:  # noqa: BLE001
                logger.exception("Failed to stop the transcript materializer")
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

        async def stop_deferred_runtime_startup() -> None:
            for name in (
                "catalog_handoff_task",
                "catalogd_start_task",
                "object_workers_prestart_task",
                "deferred_background_loops_task",
                "deferred_non_gating_startup_task",
                "deploy_window_loop_lag_task",
            ):
                task = getattr(app.state, name, None)
                if task is not None and not task.done():
                    task.cancel()
                    await asyncio.gather(task, return_exceptions=True)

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
            from zerg.services.transcript_materializer import stop_transcript_materializer

            await stop_semantic_v2_projector()
            await stop_transcript_materializer()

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

        await _timed_shutdown_step("deferred_runtime_startup", stop_deferred_runtime_startup)
        drained_for_cutover = False
        if not _settings.testing:
            from zerg.services.runtime_admission import runtime_admission

            drained_for_cutover = runtime_admission().state in {"draining", "drained"}
        if drained_for_cutover:
            # A drained process has closed catalog writer admission, so no
            # later step can commit a catalog write anyway. Releasing the
            # catalog first lets a warm candidate open it while this process
            # finishes the rest of its shutdown.
            await _timed_shutdown_step("catalogd_supervisor", stop_catalogd)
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
            if not drained_for_cutover:
                await _timed_shutdown_step("catalogd_supervisor", stop_catalogd)
        logger.info("Background services stopped elapsed_ms=%.1f", (time.monotonic() - shutdown_started) * 1000)
    except Exception as e:
        logger.error(f"Error during shutdown: {e}")
