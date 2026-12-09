"""Focused ownership and migration tests for the isolated catalog schema."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
from datetime import UTC
from datetime import datetime
from datetime import timedelta

import pytest
from sqlalchemy import event
from sqlalchemy import text
from sqlalchemy.orm import Session

import zerg.catalogd.schema as catalog_schema
from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.schema import CatalogSchemaMismatchError
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveTimelineCard


def test_greenfield_catalog_has_pragmas_live_schema_and_identity(tmp_path):
    engine = create_catalog_engine(tmp_path / "longhouse-live.db", busy_timeout_ms=1_234)

    metadata = initialize_catalog_schema(engine)

    assert metadata.schema_version == CATALOG_SCHEMA_VERSION
    assert metadata.commit_seq == 0
    with engine.connect() as connection:
        assert connection.exec_driver_sql("PRAGMA journal_mode").scalar_one() == "wal"
        assert connection.exec_driver_sql("PRAGMA synchronous").scalar_one() == 1
        assert connection.exec_driver_sql("PRAGMA foreign_keys").scalar_one() == 1
        assert connection.exec_driver_sql("PRAGMA busy_timeout").scalar_one() == 1_234
        assert connection.exec_driver_sql("PRAGMA wal_autocheckpoint").scalar_one() == 0
        assert connection.exec_driver_sql("PRAGMA user_version").scalar_one() == CATALOG_SCHEMA_VERSION
        tables = {row[0] for row in connection.exec_driver_sql("SELECT name FROM sqlite_master WHERE type='table'").all()}
    assert {
        "catalog_meta",
        "legacy_migration_runs",
        "legacy_migration_sessions",
        "live_session_catalog",
        "live_runtime_state",
        "live_session_state",
        "live_resume_contracts",
    }.issubset(tables)
    assert not ({"fact_heads", "fact_receipts", "fact_conflicts", "fact_parity_deltas"} & tables)


def _schema_rows(engine):
    with engine.connect() as connection:
        return connection.exec_driver_sql(
            "SELECT type, name, tbl_name, sql FROM sqlite_master WHERE name != 'unrelated' ORDER BY type, name"
        ).all()


def test_empty_catalog_copied_from_template_matches_emitted_ddl(tmp_path):
    # An empty database takes the page-copied template; one holding any other
    # object runs the CREATE statements. Both must end in the same schema.
    copied = create_catalog_engine(tmp_path / "copied.db")
    emitted = create_catalog_engine(tmp_path / "emitted.db")
    with emitted.begin() as connection:
        connection.exec_driver_sql("CREATE TABLE unrelated (id INTEGER)")

    copied_meta = initialize_catalog_schema(copied)
    emitted_meta = initialize_catalog_schema(emitted)
    second_copied = create_catalog_engine(tmp_path / "second.db")
    second_meta = initialize_catalog_schema(second_copied)

    assert _schema_rows(copied) == _schema_rows(emitted)
    assert len(_schema_rows(copied)) > 100
    assert len({copied_meta.catalog_id, emitted_meta.catalog_id, second_meta.catalog_id}) == 3
    with copied.connect() as connection:
        assert connection.exec_driver_sql("PRAGMA journal_mode").scalar_one() == "wal"
        assert connection.exec_driver_sql("PRAGMA user_version").scalar_one() == CATALOG_SCHEMA_VERSION
        assert connection.exec_driver_sql("PRAGMA integrity_check").scalar_one() == "ok"
    for engine in (copied, emitted, second_copied):
        engine.dispose()


def test_greenfield_race_never_replaces_a_committed_catalog_identity(tmp_path):
    # B decides the database is empty, then A creates the whole catalog and
    # commits its identity before B writes any schema. B must not replace
    # A's catalog; failing with the same error the create_all path raises
    # (duplicate catalog_meta singleton) is acceptable.
    database = tmp_path / "longhouse-live.db"
    b_checked_empty = threading.Event()
    a_committed = threading.Event()
    b_engine = create_catalog_engine(database)

    @event.listens_for(b_engine, "after_cursor_execute")
    def pause_after_emptiness_check(conn, cursor, statement, parameters, context, executemany):
        if "COUNT(*) FROM sqlite_master" in statement and not b_checked_empty.is_set():
            b_checked_empty.set()
            assert a_committed.wait(timeout=10)

    b_outcome: list[object] = []

    def initialize_b():
        try:
            b_outcome.append(initialize_catalog_schema(b_engine))
        except Exception as exc:  # noqa: BLE001 - the outcome is asserted below
            b_outcome.append(exc)

    b_thread = threading.Thread(target=initialize_b)
    b_thread.start()
    assert b_checked_empty.wait(timeout=10)
    a_engine = create_catalog_engine(database)
    a_meta = initialize_catalog_schema(a_engine)
    a_committed.set()
    b_thread.join(timeout=20)
    assert not b_thread.is_alive()

    durable = catalog_schema.read_catalog_meta(a_engine)
    assert durable.catalog_id == a_meta.catalog_id
    (outcome,) = b_outcome
    if not isinstance(outcome, Exception):
        assert outcome.catalog_id == a_meta.catalog_id
    for engine in (a_engine, b_engine):
        engine.dispose()


def test_initialize_is_idempotent_and_preserves_catalog_identity(tmp_path):
    database = tmp_path / "longhouse-live.db"
    first_engine = create_catalog_engine(database)
    first = initialize_catalog_schema(first_engine)
    first_engine.dispose()

    second_engine = create_catalog_engine(database)
    second = initialize_catalog_schema(second_engine)

    assert second == first
    with second_engine.connect() as connection:
        assert connection.execute(text("SELECT COUNT(*) FROM catalog_meta")).scalar_one() == 1


def test_normal_catalog_restart_does_not_rescan_storage_objects(tmp_path):
    database = tmp_path / "longhouse-live.db"
    engine = create_catalog_engine(database)
    initialize_catalog_schema(engine)
    statements: list[str] = []

    def capture_sql(_connection, _cursor, statement, _parameters, _context, _executemany):
        statements.append(statement)

    event.listen(engine, "before_cursor_execute", capture_sql)
    try:
        initialize_catalog_schema(engine)
    finally:
        event.remove(engine, "before_cursor_execute", capture_sql)

    assert not any("SUM(compressed_size)" in statement for statement in statements)
    with engine.connect() as connection:
        generation = connection.exec_driver_sql(
            "SELECT accounting_generation FROM storage_telemetry_counters WHERE singleton = 1"
        ).scalar_one()
    assert generation == catalog_schema.STORAGE_TELEMETRY_ACCOUNTING_GENERATION


def test_missing_storage_telemetry_trigger_forces_reconciliation(tmp_path):
    engine = create_catalog_engine(tmp_path / "longhouse-live.db")
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.exec_driver_sql("UPDATE storage_telemetry_counters SET raw_count = 99 WHERE singleton = 1")
        connection.exec_driver_sql("DROP TRIGGER storage_telemetry_raw_insert")

    initialize_catalog_schema(engine)

    with engine.connect() as connection:
        row = connection.exec_driver_sql(
            "SELECT raw_count, accounting_generation FROM storage_telemetry_counters WHERE singleton = 1"
        ).one()
        trigger_exists = connection.exec_driver_sql(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'storage_telemetry_raw_insert'"
        ).scalar_one()
    assert row.raw_count == 0
    assert row.accounting_generation == catalog_schema.STORAGE_TELEMETRY_ACCOUNTING_GENERATION
    assert trigger_exists == 1


def test_initialize_drops_retired_fact_reducer_tables_and_clears_generation_marker(tmp_path):
    engine = create_catalog_engine(tmp_path / "longhouse-live.db")
    initialize_catalog_schema(engine)
    old_received = datetime(2026, 12, 9, 18, 20, 0, tzinfo=UTC)
    session_id = "11111111-1111-4111-8111-111111111111"
    run_id = "22222222-2222-4222-8222-222222222222"
    act_value = json.dumps(
        {
            "authority_class": "provider_runtime",
            "provider": "claude",
            "session_id": session_id,
            "run_id": run_id,
            "kind": "thinking",
            "raw_kind": "thinking",
            "tool_name": None,
            "source": "claude_print",
            "observed_at": old_received.isoformat().replace("+00:00", "Z"),
            "valid_until": (old_received + timedelta(seconds=90)).isoformat().replace("+00:00", "Z"),
        },
        sort_keys=True,
        separators=(",", ":"),
    )
    with engine.begin() as connection:
        connection.exec_driver_sql(
            "CREATE TABLE fact_heads ("
            "family TEXT, subject_key TEXT, source TEXT, source_epoch TEXT, session_id TEXT, "
            "ordering_mode TEXT, source_seq INTEGER, evidence_hash TEXT, observed_at TEXT, "
            "valid_until TEXT, value_json TEXT, raw_locator TEXT, updated_commit_seq INTEGER, received_at TEXT)"
        )
        connection.exec_driver_sql(
            "INSERT INTO fact_heads VALUES (?, ?, ?, ?, ?, 'observed_at', NULL, ?, ?, ?, ?, NULL, 7, ?)",
            (
                "activity",
                f"run:{run_id}",
                "claude_print",
                run_id,
                session_id,
                "a" * 64,
                old_received.isoformat(),
                (old_received + timedelta(seconds=90)).isoformat(),
                act_value,
                old_received.isoformat(),
            ),
        )
        connection.exec_driver_sql("CREATE TABLE fact_receipts (id INTEGER PRIMARY KEY)")
        connection.exec_driver_sql("CREATE TABLE fact_conflicts (id INTEGER PRIMARY KEY)")
        connection.exec_driver_sql("CREATE TABLE fact_parity_deltas (delta_key TEXT PRIMARY KEY)")
        connection.exec_driver_sql("UPDATE catalog_meta SET fact_reducer_generation = 'legacy-gen' WHERE singleton = 1")

    metadata = initialize_catalog_schema(engine)

    assert metadata.schema_version == CATALOG_SCHEMA_VERSION
    with engine.connect() as connection:
        tables = set(connection.exec_driver_sql("SELECT name FROM sqlite_master WHERE type='table'").scalars())
        marker = connection.exec_driver_sql("SELECT fact_reducer_generation FROM catalog_meta WHERE singleton = 1").scalar_one()
        row = (
            connection.exec_driver_sql(
                "SELECT activity_kind, activity_received_at FROM live_session_state WHERE session_id = ?",
                (session_id,),
            )
            .mappings()
            .one()
        )
    assert not ({"fact_heads", "fact_receipts", "fact_conflicts", "fact_parity_deltas"} & tables)
    assert marker is None
    assert row["activity_kind"] == "thinking"
    assert str(row["activity_received_at"]).startswith("2026-12-09 18:20:00")

    # Idempotent on restart.
    assert initialize_catalog_schema(engine).schema_version == CATALOG_SCHEMA_VERSION


def test_existing_live_database_gets_safe_additive_columns(tmp_path):
    database = tmp_path / "longhouse-live.db"
    engine = create_catalog_engine(database)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.exec_driver_sql("ALTER TABLE live_session_catalog DROP COLUMN device_name")

    # Model metadata is process-global; removing a physical nullable column is
    # enough to exercise the same additive path used by a newly added model
    # column without mutating that shared metadata.
    restored = initialize_catalog_schema(engine)

    assert restored.schema_version == CATALOG_SCHEMA_VERSION
    with engine.connect() as connection:
        columns = {row[1] for row in connection.exec_driver_sql("PRAGMA table_info(live_session_catalog)").all()}
    assert "device_name" in columns


def test_connection_adapter_identity_columns_are_additive_and_uniquely_indexed(tmp_path):
    engine = create_catalog_engine(tmp_path / "longhouse-live.db")
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.exec_driver_sql("DROP INDEX ux_live_connection_adapter_identity")
        connection.exec_driver_sql("ALTER TABLE live_session_connections DROP COLUMN lease_generation")
        connection.exec_driver_sql("ALTER TABLE live_session_connections DROP COLUMN adapter_connection_id")

    initialize_catalog_schema(engine)

    with engine.connect() as connection:
        columns = {row[1]: row for row in connection.exec_driver_sql("PRAGMA table_info(live_session_connections)")}
        indexes = {row[1]: row for row in connection.exec_driver_sql("PRAGMA index_list(live_session_connections)")}
    assert columns["adapter_connection_id"][3] == 0
    assert columns["lease_generation"][3] == 0
    assert indexes["ux_live_connection_adapter_identity"][2] == 1
    assert LiveSessionConnection.__table__.c.adapter_connection_id.nullable is True
    assert LiveSessionConnection.__table__.c.lease_generation.nullable is True


@pytest.mark.parametrize(
    ("user_version", "metadata_version"),
    [
        (0, CATALOG_SCHEMA_VERSION),
        (CATALOG_SCHEMA_VERSION - 1, CATALOG_SCHEMA_VERSION),
        (CATALOG_SCHEMA_VERSION, CATALOG_SCHEMA_VERSION - 1),
    ],
)
def test_metadata_and_user_version_mismatch_is_typed(tmp_path, user_version, metadata_version):
    engine = create_catalog_engine(tmp_path / "longhouse-live.db")
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.exec_driver_sql(f"PRAGMA user_version={user_version}")
        if metadata_version != CATALOG_SCHEMA_VERSION:
            connection.exec_driver_sql("PRAGMA ignore_check_constraints=ON")
            connection.exec_driver_sql(
                "UPDATE catalog_meta SET schema_version = ? WHERE singleton = 1",
                (metadata_version,),
            )

    with pytest.raises(CatalogSchemaMismatchError):
        initialize_catalog_schema(engine)


def test_version_bump_requires_an_explicit_migration(tmp_path, monkeypatch):
    engine = create_catalog_engine(tmp_path / "longhouse-live.db")
    initialize_catalog_schema(engine)
    next_version = CATALOG_SCHEMA_VERSION + 1
    monkeypatch.setattr(catalog_schema, "CATALOG_SCHEMA_VERSION", next_version)

    with pytest.raises(
        catalog_schema.CatalogSchemaMigrationError,
        match=f"missing catalog schema migration {CATALOG_SCHEMA_VERSION}->{next_version}",
    ):
        initialize_catalog_schema(engine)


def test_registered_version_migration_updates_both_markers_atomically(tmp_path, monkeypatch):
    engine = create_catalog_engine(tmp_path / "longhouse-live.db")
    initialize_catalog_schema(engine)

    def migrate(connection):
        connection.exec_driver_sql("CREATE TABLE catalog_v2_proof (value INTEGER NOT NULL)")

    next_version = CATALOG_SCHEMA_VERSION + 1
    monkeypatch.setattr(catalog_schema, "CATALOG_SCHEMA_VERSION", next_version)
    monkeypatch.setattr(catalog_schema, "CATALOG_SCHEMA_MIGRATIONS", {CATALOG_SCHEMA_VERSION: migrate})

    metadata = initialize_catalog_schema(engine)

    assert metadata.schema_version == next_version
    with engine.connect() as connection:
        assert connection.exec_driver_sql("PRAGMA user_version").scalar_one() == next_version
        assert (
            connection.exec_driver_sql("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='catalog_v2_proof'").scalar_one()
            == 1
        )


def test_empty_human_shell_backfill_hides_live_projection(tmp_path):
    engine = create_catalog_engine(tmp_path / "longhouse-live.db")
    initialize_catalog_schema(engine)
    now = datetime.now(UTC)
    with Session(engine) as db:
        session = LiveSessionCatalog(
            session_id="empty-shell",
            provider="codex",
            environment="production",
            project="longhouse",
            started_at=now,
            last_activity_at=now,
            launch_actor="human_ui",
            launch_surface="ios",
            created_at=now,
            updated_at=now,
        )
        card = LiveTimelineCard(
            session_id="empty-shell",
            provider="codex",
            environment="production",
            project="longhouse",
            started_at=now,
            last_activity_at=now,
            archive_state="pending",
            launch_actor="human_ui",
            launch_surface="ios",
            derived_state="idle",
            parser_revision="test",
            updated_at=now,
        )
        db.add_all([session, card])
        db.commit()

    with engine.begin() as connection:
        catalog_schema._hide_empty_human_launch_shells(connection)

    with Session(engine) as db:
        assert db.get(LiveSessionCatalog, "empty-shell").hidden_from_default_timeline == 1
        assert db.get(LiveTimelineCard, "empty-shell").hidden_from_default_timeline == 1


def test_importing_schema_does_not_import_runtime_database_module():
    environment = os.environ.copy()
    command = (
        "import sys; import zerg.catalogd.schema; "
        "assert 'zerg.database' not in sys.modules, sorted(k for k in sys.modules if k.startswith('zerg.database'))"
    )

    completed = subprocess.run(
        [sys.executable, "-c", command],
        cwd=os.path.dirname(os.path.dirname(__file__)),
        env=environment,
        capture_output=True,
        text=True,
        check=False,
    )

    assert completed.returncode == 0, completed.stderr


def test_workspace_projection_is_catalog_safe():
    command = (
        "import sys; import zerg.services.workspace_suggestion_projection; "
        "assert 'zerg.database' not in sys.modules, sorted(k for k in sys.modules if k.startswith('zerg.database'))"
    )
    completed = subprocess.run(
        [sys.executable, "-c", command],
        cwd=os.path.dirname(os.path.dirname(__file__)),
        env=os.environ.copy(),
        capture_output=True,
        text=True,
        check=False,
    )
    assert completed.returncode == 0, completed.stderr


def test_catalogd_import_graph_excludes_web_and_archive_runtime():
    command = """
import sys
import zerg.catalogd.server
for forbidden in ("zerg.database", "fastapi"):
    assert forbidden not in sys.modules, (forbidden, sorted(k for k in sys.modules if k.startswith(forbidden)))
assert not any(name.startswith("zerg.routers") for name in sys.modules)
"""
    completed = subprocess.run(
        [sys.executable, "-c", command],
        cwd=os.path.dirname(os.path.dirname(__file__)),
        env=os.environ.copy(),
        capture_output=True,
        text=True,
        check=False,
    )
    assert completed.returncode == 0, completed.stderr


def test_lazy_model_package_preserves_representative_legacy_imports():
    command = """
from zerg.models import AgentSession, GUID, NotificationEvent, User
assert AgentSession.__module__ == "zerg.models.agents"
assert GUID.__module__ == "zerg.models.types"
assert NotificationEvent.__module__ == "zerg.models.notification_event"
assert User.__module__ == "zerg.models.user"
"""
    completed = subprocess.run(
        [sys.executable, "-c", command],
        cwd=os.path.dirname(os.path.dirname(__file__)),
        env=os.environ.copy(),
        capture_output=True,
        text=True,
        check=False,
    )

    assert completed.returncode == 0, completed.stderr
