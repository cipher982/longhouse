"""Main CLI entry point for Longhouse."""

import json
import sys
import time
from pathlib import Path

import typer

import zerg.bootstrap_sqlite  # noqa: F401
from zerg.build_info import BuildIdentityMissing
from zerg.build_info import load as load_build_identity
from zerg.cli.apns_smoke import apns_smoke_command
from zerg.cli.archive import app as archive_app
from zerg.cli.connect import recall
from zerg.cli.connect import recall_context
from zerg.cli.connect import ship
from zerg.cli.coordination import inbox
from zerg.cli.coordination import peers
from zerg.cli.coordination import reply
from zerg.cli.coordination import send
from zerg.cli.coordination import tail
from zerg.cli.onboard import onboard
from zerg.cli.provider import app as provider_app
from zerg.cli.render_counts import repair_render_counts
from zerg.cli.render_shadow import host_rebuild
from zerg.cli.render_shadow import render_shadow_summary
from zerg.cli.render_shadow import semantic_backfill
from zerg.cli.runtime_artifact_smoke import runtime_artifact_install_command
from zerg.cli.runtime_artifact_smoke import runtime_artifact_smoke_command
from zerg.cli.serve import hash_password
from zerg.cli.serve import init as init_command
from zerg.cli.serve import serve
from zerg.cli.serve import status
from zerg.cli.sessions import app as sessions_app
from zerg.cli.sessions import continue_session
from zerg.cli.storage_migrate import app as storage_migrate_app
from zerg.cli.translation import app as translation_app
from zerg.cli.update_manager import maybe_notify_update
from zerg.cli.update_manager import record_install_command
from zerg.cli.update_manager import upgrade_command
from zerg.cli.update_manager import version_command

app = typer.Typer(
    name="longhouse",
    help="Longhouse AI Agent Platform CLI",
    no_args_is_help=True,
)


def _emit_version(json_output: bool) -> None:
    try:
        identity = load_build_identity()
    except BuildIdentityMissing as exc:
        if json_output:
            typer.echo(json.dumps({"error": "build identity missing — rebuild", "detail": str(exc)}, indent=2))
        else:
            typer.echo(f"longhouse: build identity missing — rebuild. ({exc})", err=True)
        raise typer.Exit(code=2) from None
    if json_output:
        typer.echo(json.dumps({"installed_version": identity.qualified_version, "build": identity.as_dict()}, indent=2))
    else:
        typer.echo(f"longhouse {identity.qualified_version}")
    raise typer.Exit()


@app.callback(invoke_without_command=True)
def app_callback(
    ctx: typer.Context,
    version: bool = typer.Option(
        False,
        "--version",
        help="Show Longhouse version and exit.",
    ),
    json_output: bool = typer.Option(
        False,
        "--json",
        help="When paired with --version, emit JSON instead of text.",
        hidden=True,
    ),
) -> None:
    """Longhouse AI Agent Platform CLI."""
    if version:
        _emit_version(json_output)
    maybe_notify_update(sys.argv[1:])
    if ctx.invoked_subcommand is None:
        typer.echo(ctx.get_help())
        raise typer.Exit()


config_app = typer.Typer(help="Configuration management")
db_app = typer.Typer(help="SQLite database diagnostics and maintenance")


@config_app.command(name="show")
def config_show() -> None:
    """Show effective configuration with sources.

    Displays the merged configuration from file, environment variables,
    and defaults, indicating where each value comes from.
    """
    from zerg.cli.config_file import get_config_path
    from zerg.cli.config_file import get_effective_config_display
    from zerg.cli.config_file import load_config

    config = load_config()
    entries = get_effective_config_display(config)

    config_path = get_config_path()
    typer.echo(f"Config file: {config_path}")
    typer.echo(f"  {'exists' if config_path.exists() else 'not found'}")
    typer.echo("")
    typer.echo("Effective configuration:")
    typer.echo("-" * 50)

    for key, value, source in entries:
        source_indicator = {
            "file": typer.style("[file]", fg=typer.colors.CYAN),
            "env": typer.style("[env]", fg=typer.colors.YELLOW),
            "default": typer.style("[default]", fg=typer.colors.WHITE, dim=True),
        }.get(source, f"[{source}]")
        typer.echo(f"  {key}: {value} {source_indicator}")


_NO_DEFAULT_ENGINE_MESSAGE = (
    "No default database is configured in this process. Live-catalog Runtime Hosts "
    "deliberately defer the engine, so pass --database-url explicitly."
)


def _require_default_engine():
    from zerg.database import default_engine

    if default_engine is None:
        typer.secho(_NO_DEFAULT_ENGINE_MESSAGE, fg=typer.colors.RED, err=True)
        raise typer.Exit(code=2)
    return default_engine


def _resolve_db_engine(database_url: str | None):
    from zerg.database import make_engine

    if database_url:
        engine = make_engine(database_url)
        return engine, database_url
    engine = _require_default_engine()
    return engine, str(engine.url)


def _resolve_db_url(database_url: str | None) -> str:
    if database_url:
        return database_url
    return str(_require_default_engine().url)


@db_app.command(name="doctor")
def db_doctor(
    database_url: str | None = typer.Option(
        None,
        "--database-url",
        help="SQLite DATABASE_URL override (defaults to env).",
    ),
    live_database_url: str | None = typer.Option(
        None,
        "--live-database-url",
        help="Optional Live Store SQLite URL override (defaults to LONGHOUSE_LIVE_* env).",
    ),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
    deep: bool = typer.Option(
        False,
        "--deep",
        help="Run explicit indexed COUNT diagnostics for known maintenance backlogs.",
    ),
    identity_counts: bool = typer.Option(
        False,
        "--identity-counts",
        help="With --deep, include thread_id NULL counts that may scan large archive tables.",
    ),
    table_bytes: bool = typer.Option(
        False,
        "--table-bytes",
        help="Walk SQLite dbstat pages and include physical table/index byte usage.",
    ),
    table_bytes_cache: bool = typer.Option(
        False,
        "--table-bytes-cache",
        help="Include the full cached physical table/index byte map when available.",
    ),
    table_bytes_cache_max_age_seconds: int = typer.Option(
        86400,
        "--table-bytes-cache-max-age-seconds",
        min=1,
        help="Freshness threshold for cached table-byte samples.",
    ),
) -> None:
    """Inspect SQLite file, disk, planner, and optional backlog diagnostics."""
    from zerg.services.db_diagnostics import collect_sqlite_db_stats
    from zerg.services.db_diagnostics import collect_sqlite_deep_counts
    from zerg.services.db_diagnostics import collect_sqlite_schema_stats
    from zerg.services.db_diagnostics import collect_sqlite_store_stats
    from zerg.services.db_diagnostics import collect_sqlite_table_bytes
    from zerg.services.db_diagnostics import load_sqlite_table_bytes_cache
    from zerg.services.db_diagnostics import sqlite_db_paths

    engine, resolved_database_url = _resolve_db_engine(database_url)
    if live_database_url is None:
        from zerg.config import get_settings_unchecked

        live_database_url = get_settings_unchecked().live_database_url
    with engine.connect() as conn:
        payload = collect_sqlite_db_stats(resolved_database_url, db=conn)
        if payload is None:
            typer.echo("Database doctor only supports file-backed SQLite databases.", err=True)
            raise typer.Exit(code=2)
        payload["schema"] = collect_sqlite_schema_stats(conn)
        if deep:
            payload["deep_counts"] = collect_sqlite_deep_counts(conn, include_identity_counts=identity_counts)
            payload["deep_counts_skipped"] = False
        else:
            payload["deep_counts"] = None
            payload["deep_counts_skipped"] = True
        if table_bytes:
            payload["table_bytes"] = collect_sqlite_table_bytes(conn)
            payload["table_bytes_skipped"] = False
        else:
            payload["table_bytes"] = None
            payload["table_bytes_skipped"] = True
        payload["table_bytes_cache"] = load_sqlite_table_bytes_cache(
            resolved_database_url,
            max_age_seconds=table_bytes_cache_max_age_seconds,
            current_stats=payload,
            include_table_bytes=table_bytes_cache,
        )
        live_store_paths = sqlite_db_paths(live_database_url) if live_database_url else None
        live_store_db_path = live_store_paths[0].expanduser() if live_store_paths is not None else None
        if live_database_url and live_store_db_path is not None and live_store_db_path.exists():
            from zerg.database import make_live_engine

            live_engine = make_live_engine(live_database_url)
            try:
                with live_engine.connect() as live_conn:
                    payload["live_store"] = collect_sqlite_store_stats(
                        live_database_url,
                        archive_database_url=resolved_database_url,
                        db=live_conn,
                    )
            finally:
                live_engine.dispose()
        else:
            payload["live_store"] = collect_sqlite_store_stats(
                live_database_url,
                archive_database_url=resolved_database_url,
            )

    if json_output:
        typer.echo(json.dumps(payload, indent=2, sort_keys=True))
        return

    typer.echo(f"Database: {payload['db_path']}")
    typer.echo(f"  db_bytes: {payload['db_bytes']}")
    typer.echo(f"  wal_bytes: {payload['wal_bytes']}")
    typer.echo(f"  disk_free_bytes: {payload['disk_free_bytes']}")
    typer.echo(f"  backup_bytes: {payload['backup_bytes']}")
    typer.echo(f"  page_count: {payload.get('db_page_count')}")
    typer.echo(f"  freelist_count: {payload.get('db_freelist_count')}")
    if payload["deep_counts_skipped"]:
        typer.echo("  deep_counts: skipped (use --deep for explicit COUNT diagnostics)")
    if payload["table_bytes_skipped"]:
        typer.echo("  table_bytes: skipped (use --table-bytes to walk dbstat pages)")
    elif payload["table_bytes"]["available"]:
        typer.echo("  top_tables:")
        for table_name, table_payload in list(payload["table_bytes"]["tables"].items())[:8]:
            typer.echo(f"    {table_name}: {table_payload['bytes']}")
    else:
        typer.echo(f"  table_bytes: unavailable ({payload['table_bytes']['error']})")
    cache = payload["table_bytes_cache"]
    if cache["exists"]:
        age = cache["age_seconds"]
        age_text = f"{age}s ago" if age is not None else "unknown age"
        fresh_text = "fresh" if cache["fresh"] else "stale"
        typer.echo(f"  table_bytes_cache: {cache['status']} ({fresh_text}, sampled {age_text})")
        for row in cache["top_tables"][:3]:
            typer.echo(f"    cached {row['table']}: {row['bytes']}")
    else:
        suggestion = f", run {cache['suggested_command']}" if cache.get("suggested_command") else ""
        typer.echo(f"  table_bytes_cache: {cache['status']}{suggestion}")
    live_store = payload["live_store"]
    typer.echo(f"  live_store: {live_store['status']}")
    if live_store.get("db_path"):
        typer.echo(f"    path: {live_store['db_path']}")
        typer.echo(f"    db_bytes: {live_store.get('db_bytes')}")
    live_outbox = live_store.get("live_archive_outbox") or {}
    if live_outbox.get("checked") and live_outbox.get("table_exists"):
        typer.echo(
            "    outbox: "
            f"{live_outbox.get('pending_count')} pending, "
            f"{live_outbox.get('failed_count')} failed, "
            f"max_attempts={live_outbox.get('max_attempts')}"
        )
    if live_store.get("warnings"):
        typer.echo(f"    warnings: {', '.join(live_store['warnings'])}")


@db_app.command(name="reclaim-retired-render")
def db_reclaim_retired_render(
    min_age_days: int = typer.Option(7, "--min-age-days", min=1, help="Only rows retired at least this many days ago."),
    max_rows: int | None = typer.Option(None, "--max-rows", min=1, help="Stop after this many rows (default: all)."),
    skip_orphans: bool = typer.Option(False, "--skip-orphans", help="Do not sweep render files no row names."),
    dry_run: bool = typer.Option(False, "--dry-run", help="Count orphan render files only; delete nothing."),
) -> None:
    """Delete retired render objects (rows, then files), then render files no row names.

    Render is derived from raw, and raw is untouched. Runs against the live
    catalogd. Prints totals as JSON; exits 1 on an error or a file that failed
    its hash check.
    """

    import asyncio

    from zerg.catalogd.client import CatalogClient
    from zerg.services.catalogd_supervisor import catalogd_paths
    from zerg.services.raw_object_workers import storage_v2_root
    from zerg.services.render_reclaim import reclaim_retired_render
    from zerg.services.render_reclaim import sweep_orphan_render_files
    from zerg.storage_v2.object_store import FilesystemImmutableObjectStore

    _, socket_path = catalogd_paths()
    catalog = CatalogClient(socket_path)
    root = storage_v2_root()
    from zerg.services.raw_reclaim import reclaim_cutoff

    store = FilesystemImmutableObjectStore(root)
    retired_before = reclaim_cutoff(root.parent, min_age_days=min_age_days)

    async def execute() -> dict:
        result: dict = {"retired_before": retired_before.isoformat()}
        try:
            if not dry_run:
                result["retired"] = await reclaim_retired_render(catalog, store, retired_before=retired_before, max_rows=max_rows)
            if not skip_orphans and max_rows is None:
                result["orphans"] = await sweep_orphan_render_files(catalog, store, root=root, dry_run=dry_run)
        finally:
            await catalog.close()
        return result

    result = asyncio.run(execute())
    typer.echo(json.dumps(result, indent=2, sort_keys=True))
    parts = [part for key in ("retired", "orphans") if (part := result.get(key))]
    if any(part.get("error") or part.get("files_unverifiable") for part in parts):
        raise typer.Exit(code=1)


@db_app.command(name="reclaim-retired-raw")
def db_reclaim_retired_raw(
    min_age_days: int = typer.Option(7, "--min-age-days", min=1, help="Only rows retired at least this many days ago."),
    max_sources: int | None = typer.Option(None, "--max-sources", min=1, help="Stop after this many sources (default: all)."),
    dry_run: bool = typer.Option(False, "--dry-run", help="Prove and count only; mark and delete nothing."),
    max_read_mb_per_second: float = typer.Option(
        8.0, "--max-read-mb-per-second", min=0.0, help="Pace the proof's reads (0: unpaced). nice/ionice do not order NVMe reads."
    ),
) -> None:
    """Reclaim retired files only when one live source epoch preserves every record in place.

    Rows stay, marked reclaimed. Only rows retired before the oldest recovery
    point and at least --min-age-days ago are considered. Prints totals as
    JSON; exits 1 on an error or a file that failed its hash check.
    """

    import asyncio

    from zerg.catalogd.client import CatalogClient
    from zerg.services.catalogd_supervisor import catalogd_paths
    from zerg.services.raw_object_workers import storage_v2_root
    from zerg.services.raw_reclaim import reclaim_cutoff
    from zerg.services.raw_reclaim import reclaim_retired_raw
    from zerg.storage_v2.object_store import FilesystemImmutableObjectStore

    _, socket_path = catalogd_paths()
    catalog = CatalogClient(socket_path)
    root = storage_v2_root()
    retired_before = reclaim_cutoff(root.parent, min_age_days=min_age_days)

    async def execute() -> dict:
        try:
            return await reclaim_retired_raw(
                catalog,
                FilesystemImmutableObjectStore(root),
                retired_before=retired_before,
                dry_run=dry_run,
                max_sources=max_sources,
                max_read_bytes_per_second=int(max_read_mb_per_second * 1024 * 1024) or None,
                progress=lambda totals: typer.echo(json.dumps(totals, sort_keys=True), err=True),
            )
        finally:
            await catalog.close()

    result = asyncio.run(execute())
    typer.echo(json.dumps(result, indent=2, sort_keys=True))
    if any(result.get(key) for key in ("error", "files_unverifiable", "objects_unreadable", "sources_live_unreadable", "files_missing")):
        raise typer.Exit(code=1)


@db_app.command(name="io-report")
def db_io_report(
    hours: float = typer.Option(24.0, "--hours", min=0.1, help="Summarize ledger rows from the last N hours."),
) -> None:
    """Where the tenant's disk bytes went: disk writes per transcript byte, by process and catalog operation.

    Reads the io ledger the server appends every 10 minutes
    (<data>/.longhouse-metrics/io-ledger.jsonl). Prints JSON.
    """

    from datetime import UTC
    from datetime import datetime
    from datetime import timedelta

    from zerg.services.io_ledger import read_rows
    from zerg.services.io_ledger import summarize
    from zerg.services.raw_object_workers import storage_v2_root

    rows = read_rows(storage_v2_root().parent, since=datetime.now(UTC) - timedelta(hours=hours))
    typer.echo(json.dumps(summarize(rows), indent=2, sort_keys=True))


@db_app.command(name="sample-table-bytes")
def db_sample_table_bytes(
    database_url: str | None = typer.Option(
        None,
        "--database-url",
        help="SQLite DATABASE_URL override (defaults to env).",
    ),
    output_path: Path | None = typer.Option(
        None,
        "--output",
        help="Override table-byte cache artifact path.",
    ),
    timeout_seconds: int = typer.Option(
        300,
        "--timeout-seconds",
        min=1,
        help="Abort the dbstat page walk after this many seconds.",
    ),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
) -> None:
    """Sample SQLite physical table/index byte usage into a cache artifact."""
    from zerg.services.db_diagnostics import sample_sqlite_table_bytes_to_cache
    from zerg.services.db_diagnostics import sqlite_table_bytes_cache_path

    resolved_database_url = _resolve_db_url(database_url)
    try:
        payload = sample_sqlite_table_bytes_to_cache(
            resolved_database_url,
            output_path=output_path,
            timeout_seconds=timeout_seconds,
        )
    except ValueError as exc:
        if json_output:
            typer.echo(json.dumps({"status": "error", "error": str(exc)}, indent=2, sort_keys=True))
        else:
            typer.echo(str(exc), err=True)
        raise typer.Exit(code=2) from exc

    cache_path = sqlite_table_bytes_cache_path(resolved_database_url, output_path)
    if json_output:
        typer.echo(json.dumps(payload, indent=2, sort_keys=True))
    else:
        status = payload["status"]
        elapsed_ms = payload["elapsed_ms"]
        typer.echo(f"SQLite table-byte sample {status} elapsed_ms={elapsed_ms} output={cache_path}")
        if payload.get("error"):
            typer.echo(f"  error: {payload['error']}", err=True)
    if payload["status"] != "ok":
        raise typer.Exit(code=1)


@db_app.command(name="optimize")
def db_optimize(
    database_url: str | None = typer.Option(
        None,
        "--database-url",
        help="SQLite DATABASE_URL override (defaults to env).",
    ),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
) -> None:
    """Run explicit SQLite PRAGMA optimize maintenance."""
    from zerg.services.db_diagnostics import collect_sqlite_schema_stats

    engine, resolved_database_url = _resolve_db_engine(database_url)
    started = time.monotonic()
    try:
        with engine.begin() as conn:
            before = collect_sqlite_schema_stats(conn)
            result = conn.exec_driver_sql("PRAGMA optimize")
            try:
                result_rows = [list(row) for row in result.fetchall()]
            except Exception:
                result_rows = []
            after = collect_sqlite_schema_stats(conn)
    except Exception as exc:
        payload = {
            "status": "error",
            "database_url": resolved_database_url,
            "pragma": "PRAGMA optimize",
            "elapsed_ms": round((time.monotonic() - started) * 1000, 1),
            "error": str(exc),
        }
        if json_output:
            typer.echo(json.dumps(payload, indent=2, sort_keys=True))
        else:
            typer.echo(f"SQLite optimize failed: {exc}", err=True)
        raise typer.Exit(code=1) from exc

    payload = {
        "status": "ok",
        "database_url": resolved_database_url,
        "pragma": "PRAGMA optimize",
        "elapsed_ms": round((time.monotonic() - started) * 1000, 1),
        "result_rows": result_rows,
        "before": before,
        "after": after,
    }
    if json_output:
        typer.echo(json.dumps(payload, indent=2, sort_keys=True))
    else:
        typer.echo(f"SQLite optimize complete elapsed_ms={payload['elapsed_ms']}")


@db_app.command(name="detect-provider-duplicates")
def db_detect_provider_duplicates(
    database_url: str | None = typer.Option(
        None,
        "--database-url",
        help="SQLite DATABASE_URL override (defaults to env).",
    ),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
) -> None:
    """Detect duplicate sessions sharing one provider-native id (read-only).

    Pure SELECT — no writes (read locks only). Safe to run against the live
    corpus. The destructive merge is intentionally not implemented; this only
    reports split rows backed by a recorded provider_binding_conflict
    observation (pre-instrumentation duplicates are not covered).
    """
    from zerg.database import make_sessionmaker
    from zerg.services.agents.provider_binding_cleanup import detect_duplicate_sessions_by_provider_binding

    engine, resolved_database_url = _resolve_db_engine(database_url)
    SessionLocal = make_sessionmaker(engine)
    db = SessionLocal()
    try:
        groups = detect_duplicate_sessions_by_provider_binding(db)
    finally:
        db.close()

    payload = {
        "status": "ok",
        "database_url": resolved_database_url,
        "discovery": "provider_binding_conflict observations only",
        "coverage_note": (
            "Detects duplicates backed by a recorded conflict observation. "
            "Duplicates created before conflict-recording shipped are NOT visible here."
        ),
        "duplicate_group_count": len(groups),
        "groups": [group.to_dict() for group in groups],
    }
    if json_output:
        typer.echo(json.dumps(payload, indent=2, sort_keys=True))
        return

    if not groups:
        typer.echo("No conflict-observation-backed duplicate provider-session bindings detected.")
        typer.echo("  (Pre-instrumentation duplicates without a conflict observation are not covered.)")
        return
    typer.echo(f"Found {len(groups)} provider-native id(s) mapping to multiple sessions:")
    for group in groups:
        typer.echo(f"  {group.provider} {group.provider_session_id}")
        typer.echo(f"    sessions: {', '.join(group.session_ids)}")
        typer.echo(f"    threads:  {', '.join(group.thread_ids)}")
        typer.echo(f"    evidence: {group.evidence}")


@db_app.command(name="classify-automation")
def db_classify_automation(
    database_url: str | None = typer.Option(
        None,
        "--database-url",
        help="SQLite DATABASE_URL override (defaults to env).",
    ),
    session_ids: list[str] | None = typer.Option(
        None,
        "--session-id",
        help="Reviewed session id to mark hidden by --origin-kind. Repeat for multiple ids.",
    ),
    origin_kind: str = typer.Option(
        "hatch_automation",
        "--origin-kind",
        help="Reviewed hidden origin kind to apply: hatch_automation or test_or_canary.",
    ),
    apply_changes: bool = typer.Option(
        False,
        "--apply",
        help="Apply the origin to the reviewed --session-id values.",
    ),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
) -> None:
    """Hide reviewed session ids with a hidden origin (dry run without --apply)."""
    from sqlalchemy import inspect

    from zerg.database import make_sessionmaker
    from zerg.services.agents.automation_backfill import REVIEWABLE_HIDDEN_ORIGIN_KINDS
    from zerg.services.agents.automation_backfill import AutomationBackfillResult
    from zerg.services.agents.automation_backfill import _normalize_session_id
    from zerg.services.agents.automation_backfill import classify_reviewed_hatch_automation_sessions
    from zerg.services.agents.automation_backfill import find_existing_catalogd_session_ids
    from zerg.services.agents.automation_backfill import reclassify_catalogd_origins
    from zerg.services.catalogd_supervisor import catalogd_paths

    if apply_changes and not session_ids:
        typer.echo("--apply requires at least one reviewed --session-id.", err=True)
        raise typer.Exit(code=2)
    normalized_origin_kind = str(origin_kind or "").strip().lower().replace("-", "_")
    if normalized_origin_kind not in REVIEWABLE_HIDDEN_ORIGIN_KINDS:
        typer.echo("--origin-kind must be hatch_automation or test_or_canary.", err=True)
        raise typer.Exit(code=2)

    normalized_ids: list[str] = []
    for raw_id in session_ids or []:
        try:
            normalized_ids.append(str(_normalize_session_id(raw_id)))
        except ValueError as exc:
            typer.echo(f"Invalid --session-id {raw_id!r}: {exc}", err=True)
            raise typer.Exit(code=2) from exc

    catalog_db_path = None
    try:
        candidate_catalog_db, _ = catalogd_paths()
        if candidate_catalog_db.exists():
            catalog_db_path = candidate_catalog_db
    except (RuntimeError, OSError):
        catalog_db_path = None

    engine = None
    resolved_database_url = "catalogd"
    if database_url:
        engine, resolved_database_url = _resolve_db_engine(database_url)
    else:
        from zerg.database import default_engine

        if default_engine is None:
            if catalog_db_path is None:
                _resolve_db_engine(None)
        else:
            candidate_engine, candidate_url = _resolve_db_engine(None)
            if inspect(candidate_engine).has_table("sessions"):
                engine = candidate_engine
                resolved_database_url = candidate_url
            elif catalog_db_path is None:
                typer.secho(_NO_DEFAULT_ENGINE_MESSAGE, fg=typer.colors.RED, err=True)
                raise typer.Exit(code=2)

    catalogd_result = None
    if engine is not None:
        SessionLocal = make_sessionmaker(engine)
        db = SessionLocal()
        try:
            result = classify_reviewed_hatch_automation_sessions(
                db,
                session_ids=normalized_ids,
                apply=apply_changes,
                origin_kind=normalized_origin_kind,
            )
        finally:
            db.close()
    else:
        existing_catalogd_ids = find_existing_catalogd_session_ids(normalized_ids, catalog_db_path)
        result = AutomationBackfillResult(
            applied_session_ids=[],
            missing_session_ids=[sid for sid in normalized_ids if sid not in existing_catalogd_ids],
            already_marked_session_ids=[],
        )

    applied_ids = list(result.applied_session_ids)
    missing_ids = list(result.missing_session_ids)
    already_marked_ids = list(result.already_marked_session_ids)
    if apply_changes and normalized_ids and (catalog_db_path is not None or applied_ids):
        catalogd_result = reclassify_catalogd_origins(normalized_ids, normalized_origin_kind)
        catalogd_applied_ids = list((catalogd_result or {}).get("applied_catalogd_session_ids", []))
        catalogd_applied_set = set(catalogd_applied_ids)
        missing_ids = [sid for sid in missing_ids if sid not in catalogd_applied_set]
        applied_set = set(applied_ids)
        already_set = set(already_marked_ids)
        for sid in catalogd_applied_ids:
            if sid not in applied_set and sid not in already_set:
                applied_ids.append(sid)
                applied_set.add(sid)

    result = AutomationBackfillResult(
        applied_session_ids=applied_ids,
        missing_session_ids=missing_ids,
        already_marked_session_ids=already_marked_ids,
    )

    payload = {
        "status": "ok",
        "database_url": resolved_database_url,
        "mode": "apply_reviewed_ids" if apply_changes else "dry_run_report",
        "origin_kind": normalized_origin_kind,
        **result.to_dict(),
        "catalogd_applied": (catalogd_result or {}).get("applied_catalogd_session_ids", []),
        "catalogd_failed": (catalogd_result or {}).get("failed_catalogd_session_ids", []),
        "searchd_failed": (catalogd_result or {}).get("searchd_failed_session_ids", []),
    }
    if json_output:
        typer.echo(json.dumps(payload, indent=2, sort_keys=True))
        return

    if apply_changes:
        typer.echo(f"Applied {normalized_origin_kind} origin to {len(result.applied_session_ids)} reviewed session(s).")
    else:
        typer.echo("Dry run only. Pass --apply with reviewed --session-id values to hide rows.")
    if result.missing_session_ids:
        typer.echo(f"Missing session ids: {', '.join(result.missing_session_ids)}")
    if result.already_marked_session_ids:
        typer.echo(f"Already marked: {', '.join(result.already_marked_session_ids)}")
    if catalogd_result is not None:
        searchd_failed = catalogd_result.get("searchd_failed_session_ids", [])
        typer.echo(
            f"Catalogd/storage reclassified: {len(catalogd_result['applied_catalogd_session_ids'])}; "
            f"catalogd failed: {len(catalogd_result['failed_catalogd_session_ids'])}; "
            f"searchd failed: {len(searchd_failed)}"
        )
        if searchd_failed:
            typer.echo(f"  searchd reclassify failures: {', '.join(session.get('session_id', '?') for session in searchd_failed)}")


@db_app.command(name="mark-automation-machine")
def db_mark_automation_machine(
    device_id: str = typer.Argument(..., help="Machine id as its credential reports it (e.g. clifford-sauron)."),
    off: bool = typer.Option(False, "--off", help="Clear the flag. Already-hidden history stays hidden."),
    owner_id: int | None = typer.Option(None, "--owner-id", help="Owner of the machine (defaults to the single-tenant owner)."),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
) -> None:
    """Mark a machine's credentials as automation and hide what it already shipped.

    Sessions it ships without launch provenance of their own become automation
    (docs/specs/automation-machine-credentials.md).
    """

    from zerg.services.agents.automation_backfill import set_automation_machine

    result = set_automation_machine(device_id, automation=not off, owner_id=owner_id)
    if json_output:
        typer.echo(json.dumps(result, indent=2, sort_keys=True))
    else:
        if not result["found"]:
            typer.echo(f"No active credential for machine {device_id!r} (owner {result['owner_id']}).", err=True)
        else:
            state = "automation" if result["automation"] else "not automation"
            typer.echo(
                f"{device_id}: {result['tokens_updated']} credential(s) marked {state}; "
                f"{result['sessions_reclassified']} session(s) newly hidden; {result['sessions_mirrored']} mirrored to search; "
                f"searchd failures: {len(result['searchd_failures'])}."
            )
    if not result["found"] or result["searchd_failures"]:
        raise typer.Exit(code=1)


@db_app.command(name="reconcile-session-visibility")
def db_reconcile_session_visibility(
    database_url: str | None = typer.Option(None, "--database-url", help="SQLite DATABASE_URL override (defaults to env)."),
    apply_changes: bool = typer.Option(False, "--apply", help="Persist canonical visibility corrections."),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
) -> None:
    """Evaluate every session against the canonical presentation policy."""

    from sqlalchemy import inspect

    from zerg.catalogd.client import CatalogRemoteError
    from zerg.catalogd.client import CatalogUnavailable
    from zerg.database import make_sessionmaker
    from zerg.services.agents.automation_backfill import reconcile_catalogd_all_visibility
    from zerg.services.agents.automation_backfill import reconcile_derived_visibility
    from zerg.services.agents.automation_backfill import reconcile_legacy_session_visibility

    stores: list[dict[str, object]] = []
    legacy_payload: dict[str, object] | None = None
    try:
        engine, resolved_database_url = _resolve_db_engine(database_url)
        if inspect(engine).has_table("sessions"):
            SessionLocal = make_sessionmaker(engine)
            db = SessionLocal()
            try:
                result = reconcile_legacy_session_visibility(db, apply=apply_changes)
            finally:
                db.close()
            derived = {"applied": [], "failed": []}
            if apply_changes and result.derived_visibility_rows:
                derived = reconcile_derived_visibility(result.derived_visibility_rows)
            legacy_payload = {
                "status": "ok" if not derived["failed"] else "partial",
                "database_url": resolved_database_url,
                "mode": "apply" if apply_changes else "dry_run",
                **result.to_dict(),
                "derived_applied_count": len(derived["applied"]),
                "derived_failures": derived["failed"],
            }
            stores.append({"store": "legacy", **legacy_payload})
    except (RuntimeError, OSError, typer.Exit):
        legacy_payload = None

    # Catalogd runs last because it owns the current source commit sequence;
    # its mirror must be the final write when both generations coexist.
    try:
        catalog_result = reconcile_catalogd_all_visibility(apply=apply_changes)
    except (CatalogUnavailable, CatalogRemoteError, RuntimeError, OSError):
        catalog_result = None
    catalog_payload: dict[str, object] | None = None
    if catalog_result is not None:
        catalog_payload = {
            "status": "ok" if not catalog_result["derived_failures"] else "partial",
            "database_url": "catalogd",
            **catalog_result,
        }
        stores.append({"store": "catalogd", **catalog_payload})

    payload = catalog_payload or legacy_payload
    if payload is None:
        raise typer.Exit(code=2)
    payload = {
        **payload,
        "status": "partial" if any(store.get("status") != "ok" for store in stores) else "ok",
        "stores": stores,
    }
    if json_output:
        typer.echo(json.dumps(payload, indent=2, sort_keys=True))
        return
    typer.echo(
        f"Evaluated {payload['evaluated']} session(s); actionable={payload['actionable_count']}; "
        f"unresolved={payload['unresolved_hidden_count']}."
    )
    if apply_changes:
        typer.echo(
            f"Reconciled {len(stores)} store(s); mirrored {payload['derived_applied_count']} correction(s); "
            f"failures={len(payload['derived_failures'])}."
        )


db_app.command(name="repair-render-counts")(repair_render_counts)
db_app.command(name="render-shadow")(render_shadow_summary)
db_app.command(name="host-rebuild")(host_rebuild)
db_app.command(name="semantic-backfill")(semantic_backfill)


@db_app.command(name="backfill-hatch-lineage")
def db_backfill_hatch_lineage(
    runs_dir: Path | None = typer.Option(None, "--runs-dir", help="Hatch runs directory (defaults to ~/.local/state/hatch/runs)."),
    apply_changes: bool = typer.Option(False, "--apply", help="Apply resolved Hatch parent lineage and automation origin."),
    owner_id: int | None = typer.Option(None, "--owner-id", help="Owner ID override."),
    json_output: bool = typer.Option(False, "--json", help="Emit JSON."),
) -> None:
    """Link discovered Hatch child sessions to their caller_session_id from manifest.json."""
    from zerg.services.agents.automation_backfill import backfill_hatch_run_lineage

    result = backfill_hatch_run_lineage(runs_dir=runs_dir, apply=apply_changes, owner_id=owner_id)
    if json_output:
        typer.echo(json.dumps(result, indent=2, sort_keys=True))
        return
    typer.echo(
        f"Scanned {result['manifests_scanned']} Hatch manifests; "
        f"with lineage={result['manifests_with_lineage']}; "
        f"resolved in catalog={result['resolved_children']}; "
        f"applied={result['applied_count']}."
    )


app.add_typer(sessions_app, name="sessions", help="Session inspection commands")
app.add_typer(config_app, name="config", help="Configuration management")
app.add_typer(db_app, name="db", help="SQLite database diagnostics and maintenance")
app.add_typer(storage_migrate_app, name="storage-migrate", help="Storage-v2 repairs and the legacy-conversion record")
app.add_typer(translation_app, name="translation", help="Read-only provider tool translation evaluation")
app.add_typer(provider_app, name="provider", help="Provider contracts and automation-factory diagnostics")
app.add_typer(archive_app, name="archive", help="Archive backlog inspection and control")

for command in (serve, status, peers, tail, send, inbox, reply, ship, recall, recall_context):
    app.command()(command)

app.command(name="hash-password")(hash_password)
app.command(name="init")(init_command)

app.command(name="continue")(continue_session)
app.command(name="version")(version_command)
app.command(name="upgrade")(upgrade_command)
app.command(hidden=True, name="record-install")(record_install_command)
app.command(hidden=True, name="runtime-artifact-install")(runtime_artifact_install_command)
app.command(hidden=True, name="runtime-artifact-smoke")(runtime_artifact_smoke_command)
app.command(hidden=True, name="apns-smoke")(apns_smoke_command)


@app.command()
def migrate(
    database_url: str | None = typer.Option(
        None,
        "--database-url",
        help="SQLite DATABASE_URL override (defaults to env).",
    ),
    apply: bool = typer.Option(False, "--apply", help="Apply pending heavy migrations."),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
    schema_converge: bool = typer.Option(
        True,
        "--schema-converge/--no-schema-converge",
        help="Run lightweight startup schema convergence before planning heavy migrations.",
    ),
) -> None:
    """Plan or apply explicit heavy SQLite migrations."""
    from zerg.database import initialize_database
    from zerg.database import make_engine
    from zerg.db_migrations import apply_heavy_migrations
    from zerg.db_migrations import ensure_migration_ledger
    from zerg.db_migrations import plan_heavy_migrations

    engine = make_engine(database_url) if database_url else None
    if schema_converge:
        if not json_output:
            typer.echo("Running lightweight schema convergence before heavy migration plan...")
        initialize_database(engine)
    target_engine = engine

    if target_engine is None:
        from zerg.database import default_engine

        target_engine = default_engine
    if target_engine is None:
        raise typer.Exit(code=2)

    ensure_migration_ledger(target_engine)
    plan_before = plan_heavy_migrations(target_engine)
    pending_before = [item.name for item in plan_before if item.pending]

    run_items = []
    if apply:
        run_items = apply_heavy_migrations(target_engine)

    plan_after = plan_heavy_migrations(target_engine)
    pending_after = [item.name for item in plan_after if item.pending]

    payload = {
        "schema_converged": schema_converge,
        "pending_before": pending_before,
        "pending_after": pending_after,
        "plan": [
            {
                "name": item.name,
                "description": item.description,
                "pending": item.pending,
                "reason": item.reason,
                "last_status": item.last_status,
            }
            for item in plan_after
        ],
        "applied": [{"name": item.name, "status": item.status, "details": item.details} for item in run_items],
    }

    if json_output:
        typer.echo(json.dumps(payload, indent=2))
    else:
        if pending_before:
            typer.echo(f"Pending heavy migrations: {', '.join(pending_before)}")
        else:
            typer.echo("No heavy migrations pending.")
        if run_items:
            for item in run_items:
                details = f" ({item.details})" if item.details else ""
                typer.echo(f"- {item.name}: {item.status}{details}")
        if apply and pending_after:
            typer.echo(f"Still pending: {', '.join(pending_after)}")

    if apply and pending_after:
        raise typer.Exit(code=1)


@app.command(hidden=True, name="rebuild-session")
def rebuild_session(
    session_id: str = typer.Argument(..., help="Session UUID to rebuild from SessionObservation."),
    runtime_key: str | None = typer.Option(
        None,
        "--runtime-key",
        help="Optional runtime key to include in the rebuild scope.",
    ),
    database_url: str | None = typer.Option(
        None,
        "--database-url",
        help="SQLite DATABASE_URL override (defaults to env).",
    ),
    json_output: bool = typer.Option(False, "--json", help="Emit machine-readable JSON."),
) -> None:
    """Rebuild one session's projections; reducer errors are reported after committing partial output."""
    from uuid import UUID

    from zerg import database as database_module
    from zerg.database import initialize_database
    from zerg.database import make_engine
    from zerg.database import make_sessionmaker
    from zerg.services.session_observation_rebuild import SessionObservationRebuildCoverageError
    from zerg.services.session_observation_rebuild import rebuild_session_observation_projections

    try:
        parsed_session_id = UUID(str(session_id))
    except ValueError as exc:
        raise typer.BadParameter("session_id must be a UUID") from exc

    if database_url:
        engine = make_engine(database_url)
        initialize_database(engine)
        session_factory = make_sessionmaker(engine)
    else:
        initialize_database()
        session_factory = database_module.default_session_factory
    if session_factory is None:
        raise typer.Exit(code=2)

    with session_factory() as db:
        try:
            result = rebuild_session_observation_projections(db, session_id=parsed_session_id, runtime_key=runtime_key)
        except SessionObservationRebuildCoverageError as exc:
            db.rollback()
            if json_output:
                typer.echo(json.dumps({"error": "coverage_gap", "detail": str(exc)}, indent=2, sort_keys=True))
            else:
                typer.echo(f"Refusing rebuild: {exc}", err=True)
            raise typer.Exit(code=1) from exc
        db.commit()

    payload = {
        "session_id": str(result.session_id) if result.session_id else None,
        "runtime_key": result.runtime_key,
        "observations_seen": result.observations_seen,
        "newest_observation_db_id": result.newest_observation_db_id,
        "provider_events_reduced": result.provider_events_reduced,
        "bridge_events_reduced": result.bridge_events_reduced,
        "source_lines_reduced": result.source_lines_reduced,
        "runtime_signals_reduced": result.runtime_signals_reduced,
        "skipped_observations": result.skipped_observations,
        "reducer_errors": [error.__dict__ for error in result.reducer_errors],
        "agent_events": result.agent_events,
        "source_lines": result.source_lines,
        "runtime_states": result.runtime_states,
    }
    if json_output:
        typer.echo(json.dumps(payload, indent=2, sort_keys=True))
    else:
        typer.echo(
            "Rebuilt session "
            f"{parsed_session_id}: observations={result.observations_seen}, "
            f"events={result.agent_events}, source_lines={result.source_lines}, "
            f"runtime_states={result.runtime_states}, errors={len(result.reducer_errors)}"
        )
    if result.reducer_errors:
        raise typer.Exit(code=1)


@app.command(name="embedd")
def embedd_cmd(
    host: str = typer.Option("127.0.0.1", "--host", help="Host interface to bind when not using --socket."),
    port: int = typer.Option(8090, "--port", help="TCP port to bind when not using --socket."),
    socket: str | None = typer.Option(None, "--socket", help="Unix domain socket path (overrides --host/--port)."),
    socket_mode: str = typer.Option("0666", "--socket-mode", help="Octal permissions for Unix socket."),
    model_dir: str | None = typer.Option(None, "--model-dir", help="Pre-provisioned ONNX model directory."),
) -> None:
    """Run the shared stateless ONNX embedding daemon (longhouse-embedd)."""
    from zerg.embedd.server import run_embedd

    run_embedd(
        host=host,
        port=port,
        socket_path=socket,
        socket_mode=int(socket_mode, 8),
        model_dir=model_dir,
    )


for command in (onboard,):
    app.command()(command)


def main():
    """Entry point for the CLI."""
    app()


if __name__ == "__main__":
    main()
