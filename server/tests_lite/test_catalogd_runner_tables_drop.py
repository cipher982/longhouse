"""The 5->6 catalog migration drops the runner tables a v5 catalog carried.

Runners, a daemon that ran any shell command the Runtime Host sent, were
removed; the Machine Agent carries every remote operation. Their identities,
jobs, enrollment tokens and incidents go with the code.
"""

from __future__ import annotations

from sqlalchemy import inspect

from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema

_RUNNER_TABLES = {"runners", "runner_jobs", "runner_enroll_tokens", "runner_health_incidents"}


def _tables(engine) -> set[str]:
    with engine.connect() as connection:
        return set(inspect(connection).get_table_names())


def test_v5_catalog_loses_runner_tables(tmp_path):
    database = tmp_path / "longhouse-live.db"
    engine = create_catalog_engine(database)
    initialize_catalog_schema(engine)
    assert not _tables(engine) & _RUNNER_TABLES

    # Rewind to v5 with the runner tables as v5 declared them, one row each.
    with engine.begin() as connection:
        connection.exec_driver_sql("CREATE TABLE runners (id INTEGER PRIMARY KEY, owner_id INTEGER, name VARCHAR)")
        connection.exec_driver_sql("CREATE TABLE runner_enroll_tokens (id INTEGER PRIMARY KEY, owner_id INTEGER)")
        connection.exec_driver_sql("CREATE TABLE runner_jobs (id VARCHAR PRIMARY KEY, runner_id INTEGER REFERENCES runners(id))")
        connection.exec_driver_sql(
            "CREATE TABLE runner_health_incidents (id INTEGER PRIMARY KEY, runner_id INTEGER REFERENCES runners(id))"
        )
        connection.exec_driver_sql("INSERT INTO runners VALUES (1, 1, 'cinder')")
        connection.exec_driver_sql("INSERT INTO runner_jobs VALUES ('j', 1)")
        connection.exec_driver_sql("INSERT INTO runner_health_incidents VALUES (1, 1)")
        connection.exec_driver_sql("UPDATE catalog_meta SET schema_version = 5 WHERE singleton = 1")
        connection.exec_driver_sql("PRAGMA user_version=5")
    engine.dispose()

    engine = create_catalog_engine(database)
    metadata = initialize_catalog_schema(engine)

    assert metadata.schema_version == CATALOG_SCHEMA_VERSION
    assert not _tables(engine) & _RUNNER_TABLES
    engine.dispose()
