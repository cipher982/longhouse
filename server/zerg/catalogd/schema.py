"""Schema ownership for the isolated catalog process.

This module deliberately does not import :mod:`zerg.database`.  ``catalogd``
is the only process allowed to open the live catalog once the v2 cutover is
complete, so its engine configuration and additive startup migration live at
this boundary rather than inheriting the Runtime Host's database globals.
"""

from __future__ import annotations

import hashlib
import json
import os
import uuid
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path

from sqlalchemy import BigInteger
from sqlalchemy import CheckConstraint
from sqlalchemy import Column
from sqlalchemy import Connection
from sqlalchemy import Engine
from sqlalchemy import Integer
from sqlalchemy import MetaData
from sqlalchemy import Table
from sqlalchemy import Text
from sqlalchemy import UniqueConstraint
from sqlalchemy import create_engine
from sqlalchemy import event
from sqlalchemy import inspect
from sqlalchemy import select
from sqlalchemy import text
from sqlalchemy.engine import make_url
from sqlalchemy.pool import StaticPool
from sqlalchemy.schema import CreateColumn

from zerg.catalogd.models import CatalogBase
from zerg.catalogd.read_deadline import PROGRESS_HANDLER_INSTRUCTIONS
from zerg.catalogd.read_deadline import interrupt_expired_read
from zerg.models.live_store import LiveBase

# Do not bump this to ship a catalog change. The release labels each image with
# reader bounds equal to this value (scripts/ops/runtime-schema.py) and the
# control plane refuses to deploy an image whose bounds exclude the tenant's
# current schema, so a bump stops every canary and dogfood deploy (2026-09-29
# and 2026-11-29). Do the change at startup instead, idempotently: drop or add
# what is missing, or gate a one-shot pass on a catalog_meta marker column
# (render_state_generation, fact_reducer_generation). test_catalogd_schema_pin
# fails on a bump and says this.
CATALOG_SCHEMA_VERSION = 5
CATALOG_ENGINE_POOL_SIZE = 16
CATALOG_ENGINE_POOL_OVERFLOW = 16
DEFAULT_BUSY_TIMEOUT_MS = 5_000
# v2 adds raw_source_bytes, the transcript bytes as they were on the machine,
# which the import budget counts (control-plane `import-budget.md`).
STORAGE_TELEMETRY_ACCOUNTING_GENERATION = "storage-telemetry-v2"
SESSION_RENDER_STATE_GENERATION = "session-render-state-v1"
SUBAGENT_PARENT_GENERATION = "subagent-parent-retired-v1"
HUMAN_ROOT_WORKER_FLAG_GENERATION = "human-root-worker-flag-v1"
VOCABULARY_GENERATION = "turn-step-follow-up-v1"
CONSOLE_DONE_GENERATION = "console-done-v1"
CONSOLE_RUN_ORIGIN_GENERATION = "console-run-origin-v1"
RECEIPT_ORIGIN_GENERATION = "receipt-origin-v1"


class CatalogSchemaError(RuntimeError):
    """Base class for catalog schema startup failures."""


class CatalogSchemaMismatchError(CatalogSchemaError):
    """The durable schema markers disagree or are not readable by this build."""


class CatalogSchemaMigrationError(CatalogSchemaError):
    """A model change cannot be applied as a safe additive migration."""


@dataclass(frozen=True, slots=True)
class CatalogMeta:
    """The singleton durable identity and ordering state for one catalog."""

    catalog_id: uuid.UUID
    schema_version: int
    commit_seq: int
    created_at: datetime
    updated_at: datetime
    deployment_activation_image_digest: str | None = None
    deployment_activation_generation: str | None = None
    deployment_activation_at: datetime | None = None


@dataclass(frozen=True, slots=True)
class DeploymentActivation:
    """Exact image/generation receipt that may reopen a restarted candidate."""

    image_digest: str
    generation: str
    activated_at: datetime


_catalog_metadata = MetaData()
catalog_meta = Table(
    "catalog_meta",
    _catalog_metadata,
    Column("singleton", Integer, primary_key=True),
    Column("catalog_id", Text, nullable=False),
    Column("schema_version", Integer, nullable=False),
    Column("commit_seq", Integer, nullable=False, server_default=text("0")),
    Column("created_at", Text, nullable=False),
    Column("updated_at", Text, nullable=False),
    # Durable candidate activation authority. These values are written only
    # after readiness and read-consistency proof, through catalogd's writer.
    Column("deployment_activation_image_digest", Text, nullable=True),
    Column("deployment_activation_generation", Text, nullable=True),
    Column("deployment_activation_at", Text, nullable=True),
    # Additive feature marker. Older v2 binaries ignore this column and the
    # reducer tables, so pre-cutover rollback remains possible.
    Column("fact_reducer_generation", Text, nullable=True),
    # One-shot data reconciliation marker. Additive and ignored by older
    # binaries, so it never moves the catalog schema contract.
    Column("render_state_generation", Text, nullable=True),
    # One-shot orphan-subagent adoption marker; additive like the one above.
    Column("subagent_parent_generation", Text, nullable=True),
    # One-shot release of human-launched roots a merged worker flagged; additive.
    Column("human_root_worker_flag_generation", Text, nullable=True),
    # One-shot rename of stored vocabulary (step.* facts, follow_up intent); additive.
    Column("vocabulary_generation", Text, nullable=True),
    # One-shot Console done_at backfill + user_state/storage-unread retirement; additive.
    Column("console_done_generation", Text, nullable=True),
    # One-shot backfill of launch_origin='console_turn' on Console-turn runs; additive.
    Column("console_run_origin_generation", Text, nullable=True),
    # One-shot backfill of live_session_input_receipts.origin; additive.
    Column("receipt_origin_generation", Text, nullable=True),
    # JSON {table: ISO time} of each table's last statistics refresh.
    # Additive; startup refreshes only tables whose entry is old (server.py).
    Column("planner_statistics_json", Text, nullable=True),
    CheckConstraint("singleton = 1", name="ck_catalog_meta_singleton"),
    CheckConstraint("schema_version > 0", name="ck_catalog_meta_schema_version_positive"),
    CheckConstraint("commit_seq >= 0", name="ck_catalog_meta_commit_seq_nonnegative"),
)

storage_telemetry_counters = Table(
    "storage_telemetry_counters",
    _catalog_metadata,
    Column("singleton", Integer, primary_key=True),
    Column("raw_count", BigInteger, nullable=False, server_default=text("0")),
    Column("raw_bytes", BigInteger, nullable=False, server_default=text("0")),
    Column("raw_source_bytes", BigInteger, nullable=False, server_default=text("0")),
    Column("render_count", BigInteger, nullable=False, server_default=text("0")),
    Column("render_bytes", BigInteger, nullable=False, server_default=text("0")),
    Column("media_count", BigInteger, nullable=False, server_default=text("0")),
    Column("media_bytes", BigInteger, nullable=False, server_default=text("0")),
    Column("search_projector_rows", BigInteger, nullable=False, server_default=text("0")),
    Column("search_projector_lagging", BigInteger, nullable=False, server_default=text("0")),
    Column("search_projector_failed", BigInteger, nullable=False, server_default=text("0")),
    Column("search_projector_claimed", BigInteger, nullable=False, server_default=text("0")),
    # The aggregate scan is O(catalog size), so normal restarts trust the
    # transactionally maintained counters only when the trigger generation
    # that maintained them is explicit and complete.
    Column("accounting_generation", Text, nullable=True),
    Column("updated_at", Text, nullable=False),
    CheckConstraint("singleton = 1", name="ck_storage_telemetry_counters_singleton"),
)


def _schema_generation() -> str:
    """Fingerprint every catalog-owned table shape used for daemon adoption."""

    shape: list[dict[str, object]] = []
    for metadata in (LiveBase.metadata, CatalogBase.metadata, _catalog_metadata):
        for table in metadata.sorted_tables:
            shape.append(
                {
                    "table": table.name,
                    "columns": [
                        {
                            "name": column.name,
                            "type": str(column.type),
                            "nullable": column.nullable,
                            "primary_key": column.primary_key,
                            "server_default": (str(column.server_default.arg) if column.server_default is not None else None),
                            "foreign_keys": sorted(str(key.target_fullname) for key in column.foreign_keys),
                        }
                        for column in table.columns
                    ],
                }
            )
    encoded = json.dumps(
        {"schema_version": CATALOG_SCHEMA_VERSION, "tables": shape},
        sort_keys=True,
        separators=(",", ":"),
    ).encode()
    return hashlib.sha256(encoded).hexdigest()


CATALOG_SCHEMA_GENERATION = _schema_generation()


def catalogd_ping_is_compatible(ping: dict) -> bool:
    """Whether a catalogd ping describes a daemon this process can actually use.

    Every readiness probe and the supervisor must decide this the same way. A
    ping that merely returns proves only that the socket answered, and ``ready``
    alone proves almost as little, because catalogd sets it true on every
    successful ping — so a peer owning the socket with an incompatible schema
    answers exactly like a healthy one. When the probes disagreed, the ones
    reporting healthy were the wrong ones, and those are the ones deployment and
    QA gate on.
    """

    return (
        ping.get("ready") is True
        and ping.get("schema_version") == CATALOG_SCHEMA_VERSION
        and ping.get("schema_generation") == CATALOG_SCHEMA_GENERATION
    )


def catalog_reader_ping_is_compatible(ping: dict) -> bool:
    """Whether a ping on the reader socket is a catalog reader this process can use."""

    return ping.get("role") == "reader" and catalogd_ping_is_compatible(ping)


# Every version bump must register the transaction that moves the preceding
# durable version forward. An empty registry is intentional for initial v1.
def _hide_empty_human_launch_shells(connection: Connection) -> None:
    human_launch = "(launch_actor IN ('user', 'human_ui', 'human_shell') OR launch_surface IN ('web', 'ios', 'console', 'terminal', 'api'))"
    connection.exec_driver_sql(
        "UPDATE live_session_catalog SET hidden_from_default_timeline = 1 "
        "WHERE hidden_from_default_timeline = 0 AND transcript_revision = 0 "
        "AND user_messages = 0 AND assistant_messages = 0 AND tool_calls = 0 AND " + human_launch
    )
    connection.exec_driver_sql(
        "UPDATE live_timeline_cards SET hidden_from_default_timeline = 1 "
        "WHERE hidden_from_default_timeline = 0 AND transcript_revision = 0 "
        "AND user_messages = 0 AND assistant_messages = 0 AND tool_calls = 0 AND " + human_launch
    )
    connection.exec_driver_sql(
        "UPDATE sessions SET hidden_from_default_timeline = 1 "
        "WHERE hidden_from_default_timeline = 0 AND transcript_revision = 0 "
        "AND user_messages = 0 AND assistant_messages = 0 AND tool_calls = 0 AND " + human_launch
    )


def _replace_session_messages_with_directed_inputs(connection: Connection) -> None:
    """Discard the pre-launch collaboration prototype before creating v1."""

    connection.exec_driver_sql("DROP TABLE IF EXISTS session_messages")


def _enforce_provider_session_alias_routing(connection: Connection) -> None:
    """Dedupe provider_session_id aliases, then add the unique routing index.

    Parity with the archive's ``ux_thread_aliases_provider_session_routing``:
    one provider-native session id routes to exactly one live thread. Existing
    catalogs may hold duplicate rows; keep the newest evidence deterministically
    (latest ``last_seen_at``, then highest id) before creating the index.
    """

    tables = set(inspect(connection).get_table_names())
    if "live_session_thread_aliases" not in tables:
        # A catalog this old has no alias rows; create_all builds the table
        # with the declared unique index after migrations complete.
        return
    connection.exec_driver_sql(
        """
        DELETE FROM live_session_thread_aliases
        WHERE id IN (
            WITH ranked AS (
                SELECT
                    id,
                    ROW_NUMBER() OVER (
                        PARTITION BY provider, alias_value
                        ORDER BY last_seen_at DESC, id DESC
                    ) AS rn
                FROM live_session_thread_aliases
                WHERE alias_kind = 'provider_session_id'
            )
            SELECT id FROM ranked WHERE rn > 1
        )
        """
    )
    connection.exec_driver_sql(
        "CREATE UNIQUE INDEX IF NOT EXISTS ux_live_thread_aliases_provider_session_routing "
        "ON live_session_thread_aliases(provider, alias_value) "
        "WHERE alias_kind = 'provider_session_id'"
    )


_FACT_REDUCER_V1_TABLES = ("fact_heads", "fact_receipts", "fact_conflicts")
_FACT_REDUCER_TABLES = (*_FACT_REDUCER_V1_TABLES, "fact_parity_deltas")
_FACT_REDUCER_V1_GENERATION = "edc85ddb74216aec3eca96e055a821bcd317f6ab8563c02e786f99556b1bea92"
_FACT_REDUCER_V2_GENERATION = "cb7f217f33511609b328bc480d7e63325ecafb95504bd28ffae3eb80b8c142e7"


def _fact_reducer_generation() -> str:
    shape: list[dict[str, object]] = []
    for table_name in _FACT_REDUCER_TABLES:
        table = CatalogBase.metadata.tables[table_name]
        shape.append(
            {
                "table": table_name,
                "columns": [
                    {
                        "name": column.name,
                        "type": str(column.type),
                        "nullable": column.nullable,
                        "primary_key": column.primary_key,
                        "server_default": (str(column.server_default.arg) if column.server_default is not None else None),
                    }
                    for column in table.columns
                ],
                "unique_constraints": sorted(
                    (
                        {
                            "name": constraint.name,
                            "columns": [column.name for column in constraint.columns],
                        }
                        for constraint in table.constraints
                        if isinstance(constraint, UniqueConstraint)
                    ),
                    key=lambda item: str(item["name"]),
                ),
                "indexes": sorted(
                    (
                        {
                            "name": index.name,
                            "columns": [column.name for column in index.columns],
                            "unique": bool(index.unique),
                        }
                        for index in table.indexes
                    ),
                    key=lambda item: str(item["name"]),
                ),
            }
        )
    encoded = json.dumps(shape, sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(encoded).hexdigest()


FACT_REDUCER_GENERATION = _fact_reducer_generation()


def _validate_fact_reducer_schema(bind: Engine | Connection) -> None:
    inspector = inspect(bind)
    live_tables = set(inspector.get_table_names())
    problems = [f"table:{name}" for name in sorted(set(_FACT_REDUCER_TABLES) - live_tables)]
    for table_name in set(_FACT_REDUCER_TABLES) & live_tables:
        declared = CatalogBase.metadata.tables[table_name]
        live_columns = {column["name"]: column for column in inspector.get_columns(table_name)}
        declared_columns = {column.name: column for column in declared.columns}
        if set(live_columns) != set(declared_columns):
            problems.append(f"columns:{table_name}")
        for name in set(live_columns) & set(declared_columns):
            live = live_columns[name]
            expected = declared_columns[name]
            if bool(live["nullable"]) != bool(expected.nullable):
                problems.append(f"nullability:{table_name}.{name}")
            if str(live["type"]).upper() != str(expected.type).upper():
                problems.append(f"type:{table_name}.{name}")
            live_default = live.get("default")
            expected_default = str(expected.server_default.arg).strip() if expected.server_default is not None else None
            if (str(live_default).strip() if live_default is not None else None) != expected_default:
                problems.append(f"default:{table_name}.{name}")

        live_pk = tuple(inspector.get_pk_constraint(table_name).get("constrained_columns") or ())
        declared_pk = tuple(column.name for column in declared.primary_key.columns)
        if live_pk != declared_pk:
            problems.append(f"primary-key:{table_name}")

        live_uniques = {
            (constraint.get("name"), tuple(constraint.get("column_names") or ()))
            for constraint in inspector.get_unique_constraints(table_name)
        }
        declared_uniques = {
            (constraint.name, tuple(column.name for column in constraint.columns))
            for constraint in declared.constraints
            if isinstance(constraint, UniqueConstraint)
        }
        if live_uniques != declared_uniques:
            problems.append(f"unique-constraints:{table_name}")

        live_indexes = {
            (index.get("name"), tuple(index.get("column_names") or ()), bool(index.get("unique")))
            for index in inspector.get_indexes(table_name)
        }
        declared_indexes = {(index.name, tuple(column.name for column in index.columns), bool(index.unique)) for index in declared.indexes}
        if live_indexes != declared_indexes:
            problems.append(f"indexes:{table_name}")
    if problems:
        raise CatalogSchemaMismatchError("catalog fact reducer schema is incompatible: " + ", ".join(sorted(set(problems))))


def _initialize_fact_reducer_schema(engine: Engine) -> None:
    """Atomically adopt or validate additive reducer storage on catalog v2."""

    # pysqlite does not begin a transaction for DDL on its own. Force the
    # boundary before ALTER/CREATE so an interrupted adoption cannot leave a
    # partial table set or marker column behind.
    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        try:
            _initialize_fact_reducer_schema_in_transaction(connection)
        except BaseException:
            connection.rollback()
            raise
        connection.commit()


def _initialize_fact_reducer_schema_in_transaction(connection: Connection) -> None:
    columns = {row[1] for row in connection.exec_driver_sql("PRAGMA table_info(catalog_meta)")}
    if "fact_reducer_generation" not in columns:
        connection.exec_driver_sql("ALTER TABLE catalog_meta ADD COLUMN fact_reducer_generation TEXT")
    marker = connection.exec_driver_sql("SELECT fact_reducer_generation FROM catalog_meta WHERE singleton = 1").scalar_one()
    tables = set(inspect(connection).get_table_names())
    present = set(_FACT_REDUCER_TABLES) & tables
    if marker is not None:
        if marker == _FACT_REDUCER_V1_GENERATION:
            if present != set(_FACT_REDUCER_V1_TABLES):
                raise CatalogSchemaMismatchError("catalog fact reducer v1 schema is partial")
            CatalogBase.metadata.tables["fact_parity_deltas"].create(bind=connection)
            present = set(_FACT_REDUCER_TABLES)
            marker = _FACT_REDUCER_V2_GENERATION
        if marker == _FACT_REDUCER_V2_GENERATION:
            if present != set(_FACT_REDUCER_TABLES):
                raise CatalogSchemaMismatchError("catalog fact reducer v2 schema is partial")
            head_columns = {row[1] for row in connection.exec_driver_sql("PRAGMA table_info(fact_heads)")}
            head_indexes = {row[1] for row in connection.exec_driver_sql("PRAGMA index_list(fact_heads)")}
            if "session_id" in head_columns or "ix_fact_heads_session_family_recent" in head_indexes:
                raise CatalogSchemaMismatchError("catalog fact reducer v2 schema is ambiguous")
            connection.exec_driver_sql("ALTER TABLE fact_heads ADD COLUMN session_id VARCHAR(255)")
            connection.exec_driver_sql(
                "CREATE INDEX ix_fact_heads_session_family_recent ON fact_heads(session_id, family, updated_commit_seq)"
            )
            # Schema-v2 facts lack authority classes and true launch-scoped run
            # identities. Rebuild shadow-only state instead of projecting mixed
            # generations. The surrounding BEGIN IMMEDIATE makes this atomic.
            for table_name in ("fact_parity_deltas", "fact_conflicts", "fact_receipts", "fact_heads"):
                connection.exec_driver_sql(f"DELETE FROM {table_name}")
            _validate_fact_reducer_schema(connection)
            connection.exec_driver_sql(
                "UPDATE catalog_meta SET fact_reducer_generation = ? WHERE singleton = 1",
                (FACT_REDUCER_GENERATION,),
            )
            return
        if marker != FACT_REDUCER_GENERATION:
            raise CatalogSchemaMismatchError("catalog fact reducer generation does not match this build")
        _validate_fact_reducer_schema(connection)
        return
    if present and present != set(_FACT_REDUCER_TABLES):
        raise CatalogSchemaMismatchError("catalog fact reducer adoption is partial")
    if not present:
        for table_name in _FACT_REDUCER_TABLES:
            CatalogBase.metadata.tables[table_name].create(bind=connection)
    _validate_fact_reducer_schema(connection)
    connection.exec_driver_sql(
        "UPDATE catalog_meta SET fact_reducer_generation = ? WHERE singleton = 1",
        (FACT_REDUCER_GENERATION,),
    )


def _drop_loop_mode_columns(connection: Connection) -> None:
    """Drop the per-session loop_mode column everywhere the catalog carried it.

    Loop mode (assist/autopilot) was the setting for the frozen operator loop.
    Nothing reads it any more, and a column with a server default that no
    model declares is exactly the kind of drift the schema fingerprint exists
    to catch, so the column goes rather than lingering as dead storage.
    """

    inspector = inspect(connection)
    for table_name in inspector.get_table_names():
        columns = {column["name"] for column in inspector.get_columns(table_name)}
        if "loop_mode" in columns:
            connection.exec_driver_sql(f'ALTER TABLE "{table_name}" DROP COLUMN loop_mode')


CATALOG_SCHEMA_MIGRATIONS: dict[int, Callable[[Connection], None]] = {
    1: _hide_empty_human_launch_shells,
    2: _replace_session_messages_with_directed_inputs,
    3: _enforce_provider_session_alias_routing,
    4: _drop_loop_mode_columns,
}


def create_catalog_engine(database: str | Path, *, busy_timeout_ms: int = DEFAULT_BUSY_TIMEOUT_MS) -> Engine:
    """Create the catalogd-owned SQLite engine.

    ``database`` may be a SQLAlchemy SQLite URL or a filesystem path.  The
    latter is the normal production form for ``longhouse-live.db``.
    """

    if busy_timeout_ms < 0:
        raise ValueError("busy_timeout_ms must be non-negative")

    if isinstance(database, Path):
        database_url = f"sqlite:///{database.expanduser().resolve()}"
    else:
        raw = database.strip()
        database_url = raw if raw.startswith("sqlite:") else f"sqlite:///{Path(raw).expanduser().resolve()}"

    parsed = make_url(database_url)
    if not parsed.drivername.startswith("sqlite"):
        raise ValueError("catalogd requires a SQLite database")

    connect_args: dict[str, object] = {
        "check_same_thread": False,
        "timeout": busy_timeout_ms / 1_000,
    }
    kwargs: dict[str, object] = {"connect_args": connect_args}
    if parsed.database in (None, "", ":memory:"):
        kwargs["poolclass"] = StaticPool
    else:
        # One connection per catalogd thread that touches SQLite: the writer,
        # maintenance, two projector readers, the control reader and the
        # interactive readers, plus default-executor calls. SQLAlchemy's
        # default (5, overflow 10) is smaller than that, so overflow
        # connections were opened and closed (re-running every PRAGMA below)
        # under ordinary load, and a wider read lane would have queued on the
        # pool itself.
        kwargs["pool_size"] = CATALOG_ENGINE_POOL_SIZE
        kwargs["max_overflow"] = CATALOG_ENGINE_POOL_OVERFLOW

    engine = create_engine(database_url, **kwargs)

    # Off by default, and that default is a measurement, not caution.
    #
    # Setting cache_size=64MiB and mmap_size=1GiB on the dogfood tenant (34.9GB
    # catalog, 15.6GB VM) made things sharply worse: free memory fell from
    # 2.7GB to 187MB, 300MB went to swap, sustained reads hit ~124MB/s, and
    # write p90 went from 67ms to 1027ms. cache_size is per connection on a
    # pooled engine, and mmap maps the main database while the WAL still goes
    # through the pager -- so on a host whose page cache is already smaller than
    # the database, both mostly buy eviction.
    #
    # The knobs stay because a host with real headroom would benefit. They are
    # opt-in so nobody re-derives the above by shipping it.
    cache_size_kib = os.getenv("CATALOGD_CACHE_SIZE_KIB", "")
    mmap_size_bytes = os.getenv("CATALOGD_MMAP_SIZE_BYTES", "")

    @event.listens_for(engine, "connect")
    def _configure_connection(dbapi_connection, _connection_record) -> None:
        cursor = dbapi_connection.cursor()
        try:
            cursor.execute("PRAGMA journal_mode=WAL")
            cursor.execute("PRAGMA synchronous=NORMAL")
            cursor.execute("PRAGMA foreign_keys=ON")
            cursor.execute(f"PRAGMA busy_timeout={busy_timeout_ms}")
            cursor.execute("PRAGMA wal_autocheckpoint=0")
            # wal_autocheckpoint is off (catalogd checkpoints on its own loop),
            # so nothing else shrinks the file: after a checkpoint resets the
            # log, SQLite truncates the WAL back to this size without taking a
            # blocking TRUNCATE checkpoint under write load.
            cursor.execute("PRAGMA journal_size_limit=134217728")
            if cache_size_kib.strip():
                # Negative cache_size is KiB rather than pages.
                cursor.execute(f"PRAGMA cache_size=-{int(cache_size_kib)}")
            if mmap_size_bytes.strip():
                cursor.execute(f"PRAGMA mmap_size={int(mmap_size_bytes)}")
            # Sorts and joins spill to memory instead of the data volume, whose
            # fsync is 3.81ms. Bounded by the query, not by the catalog size, so
            # this does not carry the memory risk the other two did.
            cursor.execute("PRAGMA temp_store=MEMORY")
        finally:
            cursor.close()
        # Interrupts a statement only on a thread running a read whose callers
        # have all given up (read_deadline.py); a no-op everywhere else.
        dbapi_connection.set_progress_handler(interrupt_expired_read, PROGRESS_HANDLER_INSTRUCTIONS)

    return engine


# The reader process runs two projector read threads plus its schema fence.
CATALOG_READER_ENGINE_POOL_SIZE = 4


def create_catalog_reader_engine(database_path: Path, *, busy_timeout_ms: int = DEFAULT_BUSY_TIMEOUT_MS) -> Engine:
    """Open the catalog for the read-only sibling process (catalogd/reader.py).

    ``mode=ro`` makes SQLite refuse every write at the file level and
    ``query_only`` refuses them at the statement level, so a store method that
    turned out to write fails loudly here instead of racing the one writer. The
    catalog is already in WAL mode (catalogd set it), so these connections read
    a committed snapshot without blocking or being blocked by the writer. No
    journal, checkpoint or synchronous pragma is set: those belong to the
    writer's connections.
    """

    resolved = database_path.expanduser().resolve()
    engine = create_engine(
        f"sqlite:///file:{resolved}?mode=ro&uri=true",
        connect_args={"check_same_thread": False, "timeout": busy_timeout_ms / 1_000},
        pool_size=CATALOG_READER_ENGINE_POOL_SIZE,
        max_overflow=CATALOG_READER_ENGINE_POOL_SIZE,
    )
    cache_size_kib = os.getenv("CATALOGD_CACHE_SIZE_KIB", "")
    mmap_size_bytes = os.getenv("CATALOGD_MMAP_SIZE_BYTES", "")

    @event.listens_for(engine, "connect")
    def _configure_connection(dbapi_connection, _connection_record) -> None:
        cursor = dbapi_connection.cursor()
        try:
            cursor.execute("PRAGMA query_only=ON")
            cursor.execute("PRAGMA foreign_keys=ON")
            cursor.execute(f"PRAGMA busy_timeout={busy_timeout_ms}")
            if cache_size_kib.strip():
                cursor.execute(f"PRAGMA cache_size=-{int(cache_size_kib)}")
            if mmap_size_bytes.strip():
                cursor.execute(f"PRAGMA mmap_size={int(mmap_size_bytes)}")
            cursor.execute("PRAGMA temp_store=MEMORY")
        finally:
            cursor.close()
        dbapi_connection.set_progress_handler(interrupt_expired_read, PROGRESS_HANDLER_INSTRUCTIONS)

    return engine


def _safe_additive_columns(engine: Engine, metadata: MetaData) -> list[tuple[str, str]]:
    """Add model columns that SQLite can preserve without a table rebuild.

    Anything requiring a backfill, constraint recreation, or expression
    default is rejected.  Silently starting against a partially migrated
    catalog would be worse than refusing startup.
    """

    existing_tables = set(inspect(engine).get_table_names())
    pending: list[tuple[str, str, str]] = []
    unsafe: list[str] = []
    preparer = engine.dialect.identifier_preparer

    with engine.connect() as connection:
        for table in metadata.sorted_tables:
            if table.name not in existing_tables:
                continue
            live_columns = {column["name"] for column in inspect(connection).get_columns(table.name)}
            for column in table.columns:
                if column.name in live_columns:
                    continue
                reason: str | None = None
                if column.primary_key:
                    reason = "primary key"
                elif column.unique:
                    reason = "unique constraint"
                elif column.foreign_keys:
                    reason = "foreign key"
                elif column.default is not None and column.server_default is None:
                    reason = "Python-only default"
                elif not column.nullable and column.server_default is None:
                    reason = "NOT NULL without a server default"
                elif column.server_default is not None:
                    default = getattr(column.server_default, "arg", None)
                    if not isinstance(default, (str, int, float, bool)) and not hasattr(default, "text"):
                        reason = "non-constant server default"
                if reason is not None:
                    unsafe.append(f"{table.name}.{column.name} ({reason})")
                    continue
                try:
                    ddl = str(CreateColumn(column).compile(dialect=engine.dialect))
                except Exception as exc:  # pragma: no cover - dialect failures are model-specific
                    unsafe.append(f"{table.name}.{column.name} (DDL compile failed: {exc})")
                    continue
                pending.append((table.name, column.name, ddl))

    if unsafe:
        joined = ", ".join(sorted(unsafe))
        raise CatalogSchemaMigrationError(f"catalog requires an explicit migration for: {joined}")

    if pending:
        with engine.begin() as connection:
            for table_name, _column_name, ddl in pending:
                quoted_table = preparer.quote(table_name)
                connection.exec_driver_sql(f"ALTER TABLE {quoted_table} ADD COLUMN {ddl}")
    return [(table_name, column_name) for table_name, column_name, _ddl in pending]


def _create_declared_indexes(engine: Engine, metadata: MetaData) -> None:
    """Create model-declared indexes after additive columns exist.

    SQLAlchemy's ``create_all`` skips indexes when their table already exists.
    Catalog v2 is still pre-cutover, so startup may install these bounded-table
    indexes now rather than leaving production silently unindexed.
    """

    # One sqlite_master read, not ``checkfirst`` per index: that reflects every
    # index of the table for each index it checks, which was most of catalog
    # startup (~50 ms per open, paid by every daemon and test catalog).
    with engine.begin() as connection:
        existing = set(connection.exec_driver_sql("SELECT tbl_name, name FROM sqlite_master WHERE type = 'index'").all())
        for table in metadata.sorted_tables:
            for index in table.indexes:
                if (table.name, index.name) not in existing:
                    index.create(bind=connection)


# Indexes that only ever misled the planner, dropped wherever they exist.
#
# Most raw and render objects are retired (840k of 1.05M raw rows on david010,
# 2026-11-16), and the statistics put 32 rows behind each retired_at value, so
# SQLite answered `session_id = ? AND retired_at IS NULL` by walking every live
# row in the catalog through this index instead of the session's rows: 125 ms
# on raw objects and 250 ms on render objects for a 600-row session, against
# 3 ms through the session index. Nothing selects retired rows by time, so the
# indexes had no reader to serve. Dropping them is not a schema version: the
# reader contract is unchanged, and an older binary simply recreates them.
RETIRED_AT_TRAP_INDEXES = ("ix_raw_objects_retired_at", "ix_render_objects_retired_at")


def _drop_retired_at_trap_indexes(engine: Engine) -> None:
    with engine.begin() as connection:
        existing = {name for (name,) in connection.exec_driver_sql("SELECT name FROM sqlite_master WHERE type = 'index'").all()}
        for name in RETIRED_AT_TRAP_INDEXES:
            if name in existing:
                connection.exec_driver_sql(f"DROP INDEX IF EXISTS {name}")


# Runners, a daemon that ran any shell command the Runtime Host sent, were
# removed on 2026-11-29; the Machine Agent carries every remote operation. Like
# the trap indexes above, dropping their tables does not change the reader
# contract (no schema version bump, which the deploy pipeline refuses), and an
# older binary simply recreates them empty.
RETIRED_RUNNER_TABLES = ("runner_health_incidents", "runner_jobs", "runner_enroll_tokens", "runners")


def _drop_retired_runner_tables(engine: Engine) -> None:
    with engine.begin() as connection:
        existing = {name for (name,) in connection.exec_driver_sql("SELECT name FROM sqlite_master WHERE type = 'table'").all()}
        for name in RETIRED_RUNNER_TABLES:
            if name in existing:
                connection.exec_driver_sql(f"DROP TABLE IF EXISTS {name}")


def _user_version(connection) -> int:
    return int(connection.exec_driver_sql("PRAGMA user_version").scalar_one())


def _decode_meta(row, *, expected_schema_version: int) -> CatalogMeta:
    try:
        catalog_id = uuid.UUID(str(row.catalog_id))
    except (AttributeError, TypeError, ValueError) as exc:
        raise CatalogSchemaMismatchError("catalog_meta.catalog_id is not a UUID") from exc
    if row.schema_version != expected_schema_version:
        raise CatalogSchemaMismatchError(f"catalog metadata schema_version={row.schema_version}, expected {expected_schema_version}")
    if type(row.commit_seq) is not int or row.commit_seq < 0:
        raise CatalogSchemaMismatchError("catalog_meta.commit_seq must be a non-negative integer")
    try:
        created_at = datetime.fromisoformat(str(row.created_at))
        updated_at = datetime.fromisoformat(str(row.updated_at))
    except ValueError as exc:
        raise CatalogSchemaMismatchError("catalog_meta timestamps are invalid") from exc
    if created_at.tzinfo is None or updated_at.tzinfo is None:
        raise CatalogSchemaMismatchError("catalog_meta timestamps must include a timezone")
    activation_digest = getattr(row, "deployment_activation_image_digest", None)
    activation_generation = getattr(row, "deployment_activation_generation", None)
    activation_at_raw = getattr(row, "deployment_activation_at", None)
    activation_at = None
    if activation_at_raw is not None:
        try:
            parsed_activation_at = datetime.fromisoformat(str(activation_at_raw))
            if parsed_activation_at.tzinfo is not None:
                activation_at = parsed_activation_at
        except ValueError:
            activation_at = None
    return CatalogMeta(
        catalog_id=catalog_id,
        schema_version=row.schema_version,
        commit_seq=row.commit_seq,
        created_at=created_at,
        updated_at=updated_at,
        deployment_activation_image_digest=activation_digest if isinstance(activation_digest, str) else None,
        deployment_activation_generation=activation_generation if isinstance(activation_generation, str) else None,
        deployment_activation_at=activation_at,
    )


def read_catalog_meta(engine: Engine, *, expected_schema_version: int | None = None) -> CatalogMeta:
    """Read and validate the singleton catalog metadata row and version marker."""

    if expected_schema_version is None:
        expected_schema_version = CATALOG_SCHEMA_VERSION

    with engine.connect() as connection:
        user_version = _user_version(connection)
        rows = connection.execute(select(catalog_meta)).all()
    if len(rows) != 1:
        raise CatalogSchemaMismatchError(f"catalog_meta must contain exactly one row; found {len(rows)}")
    metadata = _decode_meta(rows[0], expected_schema_version=expected_schema_version)
    if user_version != metadata.schema_version:
        raise CatalogSchemaMismatchError(
            f"PRAGMA user_version={user_version} does not match catalog metadata schema_version={metadata.schema_version}"
        )
    return metadata


def read_deployment_activation(engine: Engine) -> DeploymentActivation | None:
    """Read the complete activation receipt, or ``None`` for no evidence."""

    with engine.connect() as connection:
        row = connection.execute(
            select(
                catalog_meta.c.deployment_activation_image_digest,
                catalog_meta.c.deployment_activation_generation,
                catalog_meta.c.deployment_activation_at,
            ).where(catalog_meta.c.singleton == 1)
        ).one_or_none()
    if row is None:
        raise CatalogSchemaMismatchError("catalog_meta activation row is missing")
    digest = row.deployment_activation_image_digest
    generation = row.deployment_activation_generation
    activated_at = row.deployment_activation_at
    if not all(isinstance(value, str) and value.strip() for value in (digest, generation, activated_at)):
        return None
    try:
        parsed_at = datetime.fromisoformat(activated_at)
    except ValueError:
        return None
    if parsed_at.tzinfo is None:
        return None
    return DeploymentActivation(
        image_digest=digest.strip(),
        generation=generation.strip(),
        activated_at=parsed_at,
    )


def _migrate_catalog_schema(engine: Engine, *, from_version: int) -> None:
    if from_version > CATALOG_SCHEMA_VERSION:
        raise CatalogSchemaMismatchError(f"catalog schema_version={from_version} is newer than reader version={CATALOG_SCHEMA_VERSION}")
    for current_version in range(from_version, CATALOG_SCHEMA_VERSION):
        migration = CATALOG_SCHEMA_MIGRATIONS.get(current_version)
        if migration is None:
            raise CatalogSchemaMigrationError(f"missing catalog schema migration {current_version}->{current_version + 1}")
        next_version = current_version + 1
        now = datetime.now(UTC).isoformat()
        with engine.begin() as connection:
            durable_version = connection.execute(select(catalog_meta.c.schema_version).where(catalog_meta.c.singleton == 1)).scalar_one()
            if durable_version != current_version or _user_version(connection) != current_version:
                raise CatalogSchemaMismatchError("catalog schema markers changed during migration")
            migration(connection)
            connection.execute(
                catalog_meta.update().where(catalog_meta.c.singleton == 1).values(schema_version=next_version, updated_at=now)
            )
            connection.exec_driver_sql(f"PRAGMA user_version={next_version}")


# Per-response facts were named `turn.*` before the turn/step vocabulary
# (ARCHITECTURE.md glossary); the receipt intent `queue` is now `follow_up`.
_LEGACY_STEP_FACT_KINDS = ("turn.usage", "turn.thinking", "turn.api_error")


def _reconcile_vocabulary(engine: Engine) -> None:
    """Once per catalog, rename stored rows to the turn/step and follow-up vocabulary.

    Gated by its own ``catalog_meta`` marker, not ``CATALOG_SCHEMA_VERSION``.
    Measured on the largest dogfood catalog (844k facts, 531k renamed): 6.8 s
    in one transaction, which takes the write lock before reading the marker
    so a concurrent writer cannot fail it halfway. A legacy row whose
    step-named twin already exists (the same source line, re-shipped) is a
    duplicate and is dropped; no other legacy row is.
    """

    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        try:
            marker = connection.execute(select(catalog_meta.c.vocabulary_generation).where(catalog_meta.c.singleton == 1)).scalar_one()
            if marker != VOCABULARY_GENERATION:
                _rename_vocabulary_rows(connection)
                connection.execute(
                    catalog_meta.update().where(catalog_meta.c.singleton == 1).values(vocabulary_generation=VOCABULARY_GENERATION)
                )
        except BaseException:
            connection.rollback()
            raise
        connection.commit()


def _rename_vocabulary_rows(connection: Connection) -> None:
    tables = set(inspect(connection).get_table_names())
    placeholders = ", ".join("?" for _ in _LEGACY_STEP_FACT_KINDS)
    if "session_provider_facts" in tables:
        connection.exec_driver_sql(
            f"UPDATE OR IGNORE session_provider_facts SET kind = 'step.' || substr(kind, 6) WHERE kind IN ({placeholders})",
            _LEGACY_STEP_FACT_KINDS,
        )
        connection.exec_driver_sql(
            f"DELETE FROM session_provider_facts WHERE kind IN ({placeholders}) AND EXISTS ("
            "SELECT 1 FROM session_provider_facts twin WHERE twin.session_id = session_provider_facts.session_id "
            "AND twin.source_epoch = session_provider_facts.source_epoch "
            "AND twin.source_position = session_provider_facts.source_position "
            "AND twin.kind = 'step.' || substr(session_provider_facts.kind, 6))",
            _LEGACY_STEP_FACT_KINDS,
        )
    if "live_session_input_receipts" in tables:
        connection.exec_driver_sql("UPDATE live_session_input_receipts SET intent = 'follow_up' WHERE intent = 'queue'")


def _drop_indexes_using_columns(connection: Connection, table_name: str, dropped_columns: set[str]) -> None:
    """Drop SQLite indexes referencing columns we are about to drop."""

    index_rows = connection.exec_driver_sql(f'PRAGMA index_list("{table_name}")').all()
    for row in index_rows:
        index_name = str(row[1])
        origin = str(row[3] or "")
        # Skip SQLite internal autoindexes (primary key / unique constraints).
        if origin != "c":
            continue
        info_rows = connection.exec_driver_sql(f'PRAGMA index_info("{index_name}")').all()
        index_cols = {str(info[2]) for info in info_rows if info[2] is not None}
        if index_cols & dropped_columns:
            connection.exec_driver_sql(f'DROP INDEX IF EXISTS "{index_name}"')


# A Console turn nobody has advanced, and whose runtime has not reported, for
# this long belongs to a run that died without reporting its end. Nothing else
# ever ends it.
CONSOLE_TURN_ABANDONED_AFTER = timedelta(hours=24)
_IN_FLIGHT_TURN_STATES = "('queued', 'starting', 'active', 'draining')"


def retire_abandoned_console_turns(engine: Engine, *, now: datetime | None = None) -> int:
    """End Console turns whose runs died without reporting, at every startup.

    A turn left in flight kept its session reading as Working, kept its run open,
    blocked every later message on its thread, and (since Open/History moved to
    done_at) kept the session in Open. On 2026-12-04 the dogfood catalog held
    120, from 2026-07-17 to 2026-09-14.

    Each turn ends as ``failed`` with its receipt, run and connections, and its
    session is marked Done as of its last activity. This writes no Console
    result, so nothing turns unread, and claims no queued turn, so a stale
    message is never sent now. Returns the number of turns retired.
    """

    current = now or datetime.now(UTC)
    stamp = current.astimezone(UTC).strftime("%Y-%m-%d %H:%M:%S.%f")
    cutoff = (current - CONSOLE_TURN_ABANDONED_AFTER).astimezone(UTC).strftime("%Y-%m-%d %H:%M:%S.%f")
    with engine.connect() as connection:
        tables = set(inspect(connection).get_table_names())
        if not {"live_console_turns", "live_session_catalog"} <= tables:
            return 0
        abandoned = (
            "SELECT id FROM live_console_turns "
            f"WHERE state IN {_IN_FLIGHT_TURN_STATES} AND terminal_at IS NULL "
            "AND COALESCE(updated_at, created_at) < :cutoff"
        )
        if "live_runtime_state" in tables:
            # A turn row is written only when the turn changes state, so a turn
            # that runs for days (a fine-tuning agent woken by its own jobs) looks
            # untouched. Its runtime still reports; a dead run's does not.
            abandoned += (
                " AND NOT EXISTS (SELECT 1 FROM live_runtime_state r "
                "WHERE r.session_id = live_console_turns.session_id AND MAX("
                "COALESCE(r.last_runtime_signal_at, ''), COALESCE(r.last_progress_at, ''), "
                "COALESCE(r.last_asserted_at, '')) >= :cutoff)"
            )
        found = connection.execute(text(f"SELECT EXISTS ({abandoned})"), {"cutoff": cutoff}).scalar()
        connection.rollback()
        if not found:
            return 0
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        try:
            params = {"cutoff": cutoff, "now": stamp}
            connection.execute(text(f"CREATE TEMP TABLE abandoned_turns AS {abandoned}"), params)
            connection.execute(
                text(
                    "UPDATE live_session_catalog "
                    "SET done_at = COALESCE(last_console_result_at, last_activity_at, started_at, :now), "
                    "    updated_at = :now "
                    "WHERE done_at IS NULL AND session_id IN ("
                    "  SELECT session_id FROM live_console_turns WHERE id IN (SELECT id FROM abandoned_turns))"
                ),
                params,
            )
            if "live_session_input_receipts" in tables:
                connection.execute(
                    text(
                        "UPDATE live_session_input_receipts SET status = 'failed', updated_at = :now "
                        "WHERE status IN ('queued', 'delivering') AND id IN ("
                        "  SELECT receipt_id FROM live_console_turns WHERE id IN (SELECT id FROM abandoned_turns))"
                    ),
                    params,
                )
            if "live_session_connections" in tables:
                connection.execute(
                    text(
                        "UPDATE live_session_connections SET state = 'ended', released_at = :now, "
                        "    can_send_input = 0, can_interrupt = 0, can_terminate = 0, "
                        "    can_tail_output = 0, can_resume = 0 "
                        "WHERE released_at IS NULL AND run_id IN ("
                        "  SELECT run_id FROM live_console_turns WHERE id IN (SELECT id FROM abandoned_turns))"
                    ),
                    params,
                )
            if "live_session_runs" in tables:
                connection.execute(
                    text(
                        "UPDATE live_session_runs SET ended_at = :now, "
                        "    exit_status = COALESCE(exit_status, 'console_turn_abandoned') "
                        "WHERE ended_at IS NULL AND id IN ("
                        "  SELECT run_id FROM live_console_turns WHERE id IN (SELECT id FROM abandoned_turns))"
                    ),
                    params,
                )
            retired = connection.execute(
                text(
                    "UPDATE live_console_turns SET state = 'failed', terminal_at = :now, updated_at = :now, "
                    "    error = COALESCE(error, 'The run stopped reporting and never ended; Longhouse ended the turn.') "
                    "WHERE id IN (SELECT id FROM abandoned_turns)"
                ),
                params,
            ).rowcount
            connection.exec_driver_sql("DROP TABLE abandoned_turns")
            connection.commit()
        except BaseException:
            connection.rollback()
            raise
    return int(retired or 0)


def mirror_user_hides_from_catalog(engine: Engine, *, now: datetime | None = None) -> int:
    """Copy the owner's hide from the live catalog onto its durable rows, at every startup.

    The hide route writes ``live_session_catalog`` and mirrors it onto
    ``sessions`` and ``live_timeline_cards``; the timeline filters on
    ``sessions``. Hides made before the mirror existed, and a ``sessions`` row
    created after its catalog row was hidden, left the two disagreeing: on
    2026-12-04, 11 hidden sessions were back on the dogfood timeline. The
    catalog is the owner's record, so it wins. Returns the rows changed.
    """

    stamp = (now or datetime.now(UTC)).astimezone(UTC).strftime("%Y-%m-%d %H:%M:%S.%f")
    with engine.connect() as connection:
        tables = set(inspect(connection).get_table_names())
        if "live_session_catalog" not in tables:
            return 0
        targets = [table for table in ("sessions", "live_timeline_cards") if table in tables]
        drift = " UNION ALL ".join(
            f"SELECT 1 FROM {table} t JOIN live_session_catalog c ON c.session_id = t.session_id "
            "WHERE t.user_hidden_from_timeline != c.user_hidden_from_timeline"
            for table in targets
        )
        if not drift or not connection.execute(text(f"SELECT EXISTS ({drift})")).scalar():
            connection.rollback()
            return 0
        connection.rollback()
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        try:
            changed = 0
            for table in targets:
                changed += (
                    connection.execute(
                        text(
                            f"UPDATE {table} SET "
                            "  user_hidden_from_timeline = (SELECT c.user_hidden_from_timeline FROM live_session_catalog c "
                            f"    WHERE c.session_id = {table}.session_id), "
                            "  user_hidden_at = (SELECT c.user_hidden_at FROM live_session_catalog c "
                            f"    WHERE c.session_id = {table}.session_id), "
                            "  updated_at = :now "
                            "WHERE EXISTS (SELECT 1 FROM live_session_catalog c "
                            f"  WHERE c.session_id = {table}.session_id "
                            f"  AND c.user_hidden_from_timeline != {table}.user_hidden_from_timeline)"
                        ),
                        {"now": stamp},
                    ).rowcount
                    or 0
                )
            connection.commit()
        except BaseException:
            connection.rollback()
            raise
    return changed


def retire_cursor_transcript_twins(engine: Engine, *, now: datetime | None = None) -> int:
    """Retire every Cursor transcript-file session whose store copy renders, at every startup.

    Ingest retires a twin when either copy commits (``retire_cursor_transcript_twin``);
    this catches the ones already stored, 1,260 on the dogfood tenant on
    2026-12-04, and any a missed commit leaves. Returns the number retired.
    """

    from zerg.catalogd.store_mixins.storage import cursor_store_session_id
    from zerg.catalogd.store_mixins.storage import retire_cursor_transcript_twin

    observed_at = now or datetime.now(UTC)
    with engine.connect() as connection:
        if "sessions" not in set(inspect(connection).get_table_names()):
            return 0
        candidates = [
            str(row[0])
            for row in connection.execute(
                text(
                    "SELECT session_id FROM sessions WHERE provider = 'cursor' AND session_id = provider_session_id "
                    "AND render_state != 'retired'"
                )
            )
        ]
        twins = []
        for conversation in candidates:
            store_ready = connection.execute(
                text("SELECT 1 FROM sessions WHERE session_id = :id AND provider = 'cursor' AND render_state = 'ready'"),
                {"id": cursor_store_session_id(conversation)},
            ).first()
            if store_ready is not None:
                twins.append(conversation)
        connection.rollback()
    retired = 0
    for start in range(0, len(twins), 200):
        with engine.begin() as connection:
            for conversation in twins[start : start + 200]:
                retired += retire_cursor_transcript_twin(
                    connection, session_key=conversation, provider_session_id=conversation, observed_at=observed_at
                )
    return retired


def _reconcile_console_done_and_drop_user_state(engine: Engine) -> None:
    """One-shot migration: Console done_at backfill + retire user_state and dead storage unread columns.

    Gated by ``catalog_meta.console_done_generation`` so ``CATALOG_SCHEMA_VERSION``
    stays at 5 (see comment at top of file). Runs after additive columns exist and
    before ``_create_declared_indexes`` so dropped indexes are rebuilt cleanly.
    """

    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        try:
            meta_row = connection.execute(select(catalog_meta.c.console_done_generation).where(catalog_meta.c.singleton == 1)).first()
            if meta_row is None or meta_row[0] == CONSOLE_DONE_GENERATION:
                connection.rollback()
                return

            now = datetime.now(UTC)
            now_iso = now.isoformat()
            unread_cutoff_iso = (now - timedelta(days=30)).isoformat()
            inspector = inspect(connection)
            tables = set(inspector.get_table_names())

            if "live_session_catalog" in tables:
                cat_cols = {col["name"] for col in inspector.get_columns("live_session_catalog")}
                # 1. Migrate archived/snoozed rows to user_hidden_from_timeline=1 before dropping user_state.
                if "user_state" in cat_cols:
                    connection.exec_driver_sql(
                        "UPDATE live_session_catalog "
                        "SET user_hidden_from_timeline = 1, "
                        "    user_hidden_at = COALESCE(user_hidden_at, updated_at, ?) "
                        "WHERE user_state IN ('archived', 'snoozed') "
                        "  AND COALESCE(user_hidden_from_timeline, 0) = 0",
                        (now_iso,),
                    )
                    if "live_timeline_cards" in tables:
                        connection.exec_driver_sql(
                            "UPDATE live_timeline_cards "
                            "SET user_hidden_from_timeline = 1, "
                            "    user_hidden_at = COALESCE(user_hidden_at, ?) "
                            "WHERE session_id IN ("
                            "    SELECT session_id FROM live_session_catalog "
                            "    WHERE user_state IN ('archived', 'snoozed')"
                            ") AND COALESCE(user_hidden_from_timeline, 0) = 0",
                            (now_iso,),
                        )

                # 2. Unify Console origin_kind so SQL and Python/Rust agree on mode == "console".
                if "live_session_launch_attempts" in tables:
                    connection.exec_driver_sql(
                        "UPDATE live_session_catalog "
                        "SET origin_kind = 'console' "
                        "WHERE origin_kind IS NULL "
                        "  AND ("
                        "    EXISTS ("
                        "      SELECT 1 FROM live_session_launch_attempts la "
                        "      WHERE la.session_id = live_session_catalog.session_id "
                        "        AND la.execution_lifetime = 'one_shot'"
                        "    ) OR ("
                        "      launch_surface IN ('web', 'ios', 'api') "
                        "      AND NOT EXISTS ("
                        "        SELECT 1 FROM live_session_launch_attempts la "
                        "        WHERE la.session_id = live_session_catalog.session_id "
                        "          AND la.execution_lifetime = 'live_control'"
                        "      )"
                        "    )"
                        "  )"
                    )
                else:
                    connection.exec_driver_sql(
                        "UPDATE live_session_catalog "
                        "SET origin_kind = 'console' "
                        "WHERE origin_kind IS NULL AND launch_surface IN ('web', 'ios', 'api')"
                    )

                # 3. Backfill done_at: mark historical rows done, leaving only active/pending
                #    or recently unread non-hidden human Console sessions open.
                active_turn_clause = (
                    "EXISTS (SELECT 1 FROM live_console_turns t "
                    "WHERE t.session_id = live_session_catalog.session_id "
                    "AND t.state IN ('queued', 'starting', 'active', 'draining'))"
                    if "live_console_turns" in tables
                    else "0"
                )
                pending_interaction_clause = (
                    "EXISTS (SELECT 1 FROM live_interaction_requests ir "
                    "WHERE ir.session_id = live_session_catalog.session_id "
                    "AND ir.status = 'pending')"
                    if "live_interaction_requests" in tables
                    else "0"
                )
                connection.exec_driver_sql(
                    "UPDATE live_session_catalog "
                    "SET done_at = COALESCE(last_console_result_at, last_activity_at, started_at, ?) "
                    "WHERE done_at IS NULL "
                    "  AND NOT ("
                    "    COALESCE(origin_kind, '') = 'console' "
                    "    AND closed_at IS NULL "
                    f"    AND ({active_turn_clause} OR {pending_interaction_clause} OR ("
                    "      COALESCE(hidden_from_default_timeline, 0) = 0 "
                    "      AND COALESCE(user_hidden_from_timeline, 0) = 0 "
                    "      AND last_console_result_at IS NOT NULL "
                    "      AND (last_read_at IS NULL OR last_console_result_at > last_read_at) "
                    "      AND last_console_result_at >= ?"
                    "    ))"
                    "  )",
                    (now_iso, unread_cutoff_iso),
                )

                # 4. Drop legacy user_state columns + their indexes from live_session_catalog.
                cat_drops = {"user_state", "user_state_at"} & cat_cols
                if cat_drops:
                    _drop_indexes_using_columns(connection, "live_session_catalog", cat_drops)
                    for col_name in sorted(cat_drops):
                        connection.exec_driver_sql(f'ALTER TABLE "live_session_catalog" DROP COLUMN "{col_name}"')

            if "sessions" in tables:
                st_cols = {col["name"] for col in inspector.get_columns("sessions")}
                if "user_state" in st_cols:
                    connection.exec_driver_sql(
                        "UPDATE sessions "
                        "SET user_hidden_from_timeline = 1, "
                        "    user_hidden_at = COALESCE(user_hidden_at, updated_at, ?) "
                        "WHERE user_state IN ('archived', 'snoozed') "
                        "  AND COALESCE(user_hidden_from_timeline, 0) = 0",
                        (now_iso,),
                    )
                st_drops = {
                    "user_state",
                    "last_console_result_at",
                    "last_console_result_outcome",
                    "last_read_at",
                } & st_cols
                if st_drops:
                    _drop_indexes_using_columns(connection, "sessions", st_drops)
                    for col_name in sorted(st_drops):
                        connection.exec_driver_sql(f'ALTER TABLE "sessions" DROP COLUMN "{col_name}"')

            connection.execute(
                catalog_meta.update().where(catalog_meta.c.singleton == 1).values(console_done_generation=CONSOLE_DONE_GENERATION)
            )
        except BaseException:
            connection.rollback()
            raise
        connection.commit()


def _reconcile_receipt_origins(engine: Engine) -> None:
    """One-shot backfill: give every input receipt the origin it was written without.

    Receipts used to be written with origin NULL and reads took the origin of
    the receipt's Console turn instead. Copy that onto the receipt once (a
    `wake:` request without a turn is a wake too; anything else a person's
    send), so reads can trust the receipt. Gated on
    `catalog_meta.receipt_origin_generation`. Dogfood had 8,098 receipts on
    2026-12-08, so one statement is bounded.
    """

    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        try:
            meta_row = connection.execute(select(catalog_meta.c.receipt_origin_generation).where(catalog_meta.c.singleton == 1)).first()
            if meta_row is None or meta_row[0] == RECEIPT_ORIGIN_GENERATION:
                connection.rollback()
                return

            inspector = inspect(connection)
            tables = set(inspector.get_table_names())
            if "live_session_input_receipts" in tables and "live_console_turns" in tables:
                connection.exec_driver_sql(
                    "UPDATE live_session_input_receipts "
                    "SET origin = COALESCE("
                    "  (SELECT turn.origin FROM live_console_turns AS turn"
                    "   WHERE turn.receipt_id = live_session_input_receipts.id AND turn.origin IS NOT NULL"
                    "   LIMIT 1),"
                    "  CASE WHEN client_request_id LIKE 'wake:%' THEN 'wake' ELSE 'user' END"
                    ") "
                    "WHERE origin IS NULL"
                )

            connection.execute(
                catalog_meta.update().where(catalog_meta.c.singleton == 1).values(receipt_origin_generation=RECEIPT_ORIGIN_GENERATION)
            )
        except BaseException:
            connection.rollback()
            raise
        connection.commit()


def _reconcile_console_run_origins(engine: Engine) -> None:
    """One-shot backfill: mark runs owned by a Console turn with launch_origin='console_turn'.

    Mode is run-scoped (`latest_run.launch_origin == 'console_turn'`), so older
    Console runs created with `launch_origin = 'longhouse_spawned'` are stamped
    once here. Gated on `catalog_meta.console_run_origin_generation`.
    """

    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        try:
            meta_row = connection.execute(select(catalog_meta.c.console_run_origin_generation).where(catalog_meta.c.singleton == 1)).first()
            if meta_row is None or meta_row[0] == CONSOLE_RUN_ORIGIN_GENERATION:
                connection.rollback()
                return

            inspector = inspect(connection)
            tables = set(inspector.get_table_names())
            if "live_session_runs" in tables and "live_console_turns" in tables:
                connection.exec_driver_sql(
                    "UPDATE live_session_runs "
                    "SET launch_origin = 'console_turn' "
                    "WHERE COALESCE(launch_origin, '') != 'console_turn' "
                    "  AND id IN ("
                    "    SELECT DISTINCT run_id FROM live_console_turns WHERE run_id IS NOT NULL"
                    "  )"
                )

            connection.execute(
                catalog_meta.update()
                .where(catalog_meta.c.singleton == 1)
                .values(console_run_origin_generation=CONSOLE_RUN_ORIGIN_GENERATION)
            )
        except BaseException:
            connection.rollback()
            raise
        connection.commit()


def _reconcile_session_render_state(engine: Engine) -> None:
    """Once per catalog, re-derive ``sessions.render_state`` that raw-only commits demoted.

    ``commit_raw_object`` used to write the envelope's own ``pending`` receipt
    over the session, so any commit without a render manifest (Cursor's
    ``agent-transcripts`` projection ships raw only, by design) turned a session
    that already served a render into "archive pending / lagging", and nothing
    ever promoted it back. The only other writer of ``pending`` on a session
    (a legacy-migration render repair) clears ``current_render_generation``, and
    a migration still publishing its render holds a ``pending`` generation, so
    ``pending`` alongside a ``current`` generation that still has a live render
    object is exactly the demotion. The predicate is the inverse of the write
    path's invariant (``_session_keeps_published_render``) and idempotent.

    This is a data reconciliation, not a schema change: it is gated by its own
    marker in ``catalog_meta`` rather than by ``CATALOG_SCHEMA_VERSION``, so
    the catalog's reader contract (and the deployment pipeline that enforces
    it) is untouched and an older binary can still read the result.
    """

    with engine.begin() as connection:
        marker = connection.execute(select(catalog_meta.c.render_state_generation).where(catalog_meta.c.singleton == 1)).scalar_one()
        if marker == SESSION_RENDER_STATE_GENERATION:
            return
        connection.exec_driver_sql(
            "UPDATE sessions SET render_state = 'ready' "
            "WHERE render_state = 'pending' "
            "AND current_render_generation IS NOT NULL "
            "AND EXISTS (SELECT 1 FROM render_generations g "
            "WHERE g.generation_id = sessions.current_render_generation "
            "AND g.session_id = sessions.session_id AND g.state = 'current') "
            "AND EXISTS (SELECT 1 FROM render_objects o "
            "WHERE o.generation_id = sessions.current_render_generation AND o.retired_at IS NULL)"
        )
        connection.execute(
            catalog_meta.update().where(catalog_meta.c.singleton == 1).values(render_state_generation=SESSION_RENDER_STATE_GENERATION)
        )


def _initialize_storage_telemetry_accounting(engine: Engine) -> None:
    """Reconcile only when ownership is uncertain, then maintain O(1) counters."""

    now = datetime.now(UTC).isoformat()
    trigger_names = (
        "storage_telemetry_raw_insert",
        "storage_telemetry_raw_update",
        "storage_telemetry_raw_delete",
        "storage_telemetry_render_insert",
        "storage_telemetry_render_update",
        "storage_telemetry_render_delete",
        "storage_telemetry_media_insert",
        "storage_telemetry_media_update",
        "storage_telemetry_media_delete",
        "storage_telemetry_projector_insert",
        "storage_telemetry_projector_update",
        "storage_telemetry_projector_delete",
    )
    with engine.begin() as connection:
        counter = (
            connection.execute(
                select(
                    storage_telemetry_counters.c.singleton,
                    storage_telemetry_counters.c.accounting_generation,
                ).where(storage_telemetry_counters.c.singleton == 1)
            )
            .mappings()
            .one_or_none()
        )
        installed_triggers = {str(row[0]) for row in connection.exec_driver_sql("SELECT name FROM sqlite_master WHERE type = 'trigger'")}
        trigger_set_complete = set(trigger_names).issubset(installed_triggers)
        if counter is not None and trigger_set_complete:
            generation = counter["accounting_generation"]
            if generation == STORAGE_TELEMETRY_ACCOUNTING_GENERATION:
                return
            if generation is None:
                # Upgrade the only legacy implementation of this table. That
                # implementation rebuilt these counters at every boot and
                # installed this exact named trigger set in the same
                # transaction, so a complete set is durable ownership proof.
                connection.execute(
                    storage_telemetry_counters.update()
                    .where(storage_telemetry_counters.c.singleton == 1)
                    .values(accounting_generation=STORAGE_TELEMETRY_ACCOUNTING_GENERATION)
                )
                return

        connection.execute(storage_telemetry_counters.delete().where(storage_telemetry_counters.c.singleton == 1))
        connection.exec_driver_sql(
            """
            INSERT INTO storage_telemetry_counters (
                singleton, raw_count, raw_bytes, raw_source_bytes, render_count, render_bytes,
                media_count, media_bytes, search_projector_rows,
                search_projector_lagging, search_projector_failed,
                search_projector_claimed, accounting_generation, updated_at
            )
            SELECT
                1,
                (SELECT COUNT(*) FROM raw_objects WHERE retired_at IS NULL),
                (SELECT COALESCE(SUM(compressed_size), 0) FROM raw_objects WHERE retired_at IS NULL),
                (SELECT COALESCE(SUM(uncompressed_size), 0) FROM raw_objects WHERE retired_at IS NULL),
                (SELECT COUNT(*) FROM render_objects WHERE retired_at IS NULL),
                (SELECT COALESCE(SUM(compressed_size), 0) FROM render_objects WHERE retired_at IS NULL),
                (SELECT COUNT(*) FROM media_objects WHERE state = 'present'),
                (SELECT COALESCE(SUM(byte_size), 0) FROM media_objects WHERE state = 'present'),
                (SELECT COUNT(*) FROM projector_state WHERE projector = 'search-v2'),
                (SELECT COUNT(*) FROM projector_state
                    WHERE projector = 'search-v2' AND desired_revision > completed_revision),
                (SELECT COUNT(*) FROM projector_state
                    WHERE projector = 'search-v2' AND status IN ('failed', 'quarantined')),
                (SELECT COUNT(*) FROM projector_state
                    WHERE projector = 'search-v2' AND claim_token IS NOT NULL),
                ?,
                ?
            """,
            (STORAGE_TELEMETRY_ACCOUNTING_GENERATION, now),
        )

        for trigger_name in trigger_names:
            connection.exec_driver_sql(f"DROP TRIGGER IF EXISTS {trigger_name}")

        trigger_statements = (
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_raw_insert
            AFTER INSERT ON raw_objects WHEN NEW.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count + 1,
                    raw_bytes = raw_bytes + NEW.compressed_size,
                    raw_source_bytes = raw_source_bytes + NEW.uncompressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_raw_update
            AFTER UPDATE OF retired_at, compressed_size, uncompressed_size ON raw_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count
                        - CASE WHEN OLD.retired_at IS NULL THEN 1 ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN 1 ELSE 0 END,
                    raw_bytes = raw_bytes
                        - CASE WHEN OLD.retired_at IS NULL THEN OLD.compressed_size ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN NEW.compressed_size ELSE 0 END,
                    raw_source_bytes = raw_source_bytes
                        - CASE WHEN OLD.retired_at IS NULL THEN OLD.uncompressed_size ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN NEW.uncompressed_size ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_raw_delete
            AFTER DELETE ON raw_objects WHEN OLD.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    raw_count = raw_count - 1,
                    raw_bytes = raw_bytes - OLD.compressed_size,
                    raw_source_bytes = raw_source_bytes - OLD.uncompressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_render_insert
            AFTER INSERT ON render_objects WHEN NEW.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count + 1,
                    render_bytes = render_bytes + NEW.compressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_render_update
            AFTER UPDATE OF retired_at, compressed_size ON render_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count
                        - CASE WHEN OLD.retired_at IS NULL THEN 1 ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN 1 ELSE 0 END,
                    render_bytes = render_bytes
                        - CASE WHEN OLD.retired_at IS NULL THEN OLD.compressed_size ELSE 0 END
                        + CASE WHEN NEW.retired_at IS NULL THEN NEW.compressed_size ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_render_delete
            AFTER DELETE ON render_objects WHEN OLD.retired_at IS NULL BEGIN
                UPDATE storage_telemetry_counters SET
                    render_count = render_count - 1,
                    render_bytes = render_bytes - OLD.compressed_size,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_media_insert
            AFTER INSERT ON media_objects WHEN NEW.state = 'present' BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count + 1,
                    media_bytes = media_bytes + COALESCE(NEW.byte_size, 0),
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_media_update
            AFTER UPDATE OF state, byte_size ON media_objects BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count
                        - CASE WHEN OLD.state = 'present' THEN 1 ELSE 0 END
                        + CASE WHEN NEW.state = 'present' THEN 1 ELSE 0 END,
                    media_bytes = media_bytes
                        - CASE WHEN OLD.state = 'present' THEN COALESCE(OLD.byte_size, 0) ELSE 0 END
                        + CASE WHEN NEW.state = 'present' THEN COALESCE(NEW.byte_size, 0) ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_media_delete
            AFTER DELETE ON media_objects WHEN OLD.state = 'present' BEGIN
                UPDATE storage_telemetry_counters SET
                    media_count = media_count - 1,
                    media_bytes = media_bytes - COALESCE(OLD.byte_size, 0),
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_projector_insert
            AFTER INSERT ON projector_state WHEN NEW.projector = 'search-v2' BEGIN
                UPDATE storage_telemetry_counters SET
                    search_projector_rows = search_projector_rows + 1,
                    search_projector_lagging = search_projector_lagging
                        + CASE WHEN NEW.desired_revision > NEW.completed_revision THEN 1 ELSE 0 END,
                    search_projector_failed = search_projector_failed
                        + CASE WHEN NEW.status IN ('failed', 'quarantined') THEN 1 ELSE 0 END,
                    search_projector_claimed = search_projector_claimed
                        + CASE WHEN NEW.claim_token IS NOT NULL THEN 1 ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_projector_update
            AFTER UPDATE OF projector, desired_revision, completed_revision, status, claim_token ON projector_state BEGIN
                UPDATE storage_telemetry_counters SET
                    search_projector_rows = search_projector_rows
                        - CASE WHEN OLD.projector = 'search-v2' THEN 1 ELSE 0 END
                        + CASE WHEN NEW.projector = 'search-v2' THEN 1 ELSE 0 END,
                    search_projector_lagging = search_projector_lagging
                        - CASE WHEN OLD.projector = 'search-v2'
                            AND OLD.desired_revision > OLD.completed_revision THEN 1 ELSE 0 END
                        + CASE WHEN NEW.projector = 'search-v2'
                            AND NEW.desired_revision > NEW.completed_revision THEN 1 ELSE 0 END,
                    search_projector_failed = search_projector_failed
                        - CASE WHEN OLD.projector = 'search-v2' AND OLD.status IN ('failed', 'quarantined') THEN 1 ELSE 0 END
                        + CASE WHEN NEW.projector = 'search-v2' AND NEW.status IN ('failed', 'quarantined') THEN 1 ELSE 0 END,
                    search_projector_claimed = search_projector_claimed
                        - CASE WHEN OLD.projector = 'search-v2' AND OLD.claim_token IS NOT NULL THEN 1 ELSE 0 END
                        + CASE WHEN NEW.projector = 'search-v2' AND NEW.claim_token IS NOT NULL THEN 1 ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
            """CREATE TRIGGER IF NOT EXISTS storage_telemetry_projector_delete
            AFTER DELETE ON projector_state WHEN OLD.projector = 'search-v2' BEGIN
                UPDATE storage_telemetry_counters SET
                    search_projector_rows = search_projector_rows - 1,
                    search_projector_lagging = search_projector_lagging
                        - CASE WHEN OLD.desired_revision > OLD.completed_revision THEN 1 ELSE 0 END,
                    search_projector_failed = search_projector_failed
                        - CASE WHEN OLD.status IN ('failed', 'quarantined') THEN 1 ELSE 0 END,
                    search_projector_claimed = search_projector_claimed
                        - CASE WHEN OLD.claim_token IS NOT NULL THEN 1 ELSE 0 END,
                    updated_at = CURRENT_TIMESTAMP WHERE singleton = 1;
            END""",
        )
        for statement in trigger_statements:
            connection.exec_driver_sql(statement)


def _create_declared_schema(engine: Engine) -> None:
    LiveBase.metadata.create_all(bind=engine)
    CatalogBase.metadata.create_all(bind=engine)
    _catalog_metadata.create_all(bind=engine)


def _database_is_empty(engine: Engine) -> bool:
    with engine.connect() as connection:
        return connection.exec_driver_sql("SELECT COUNT(*) FROM sqlite_master").scalar_one() == 0


_declared_schema_ddl: tuple[str, ...] | None = None


def _declared_schema_statements() -> tuple[str, ...]:
    """The CREATE statements ``_create_declared_schema`` emits, in order.

    Compiled once per process from an in-memory catalog. Two threads racing
    here both compute the same tuple, so no lock is needed.
    """

    global _declared_schema_ddl
    if _declared_schema_ddl is None:
        template = create_catalog_engine("sqlite://")
        try:
            _create_declared_schema(template)
            with template.connect() as connection:
                rows = connection.exec_driver_sql(
                    "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' ORDER BY rowid"
                ).all()
        finally:
            template.dispose()
        _declared_schema_ddl = tuple(row[0] for row in rows)
    return _declared_schema_ddl


def _replay_declared_schema_if_empty(engine: Engine) -> bool:
    """Create the declared schema from cached DDL text if the database is empty.

    Emitting the ~300 CREATE statements through SQLAlchemy costs ~20 ms per
    catalog, almost all of it DDL compilation, and a fresh catalog is created
    per test many hundreds of times a suite. The statement text is compiled
    once per process and replayed here. The emptiness recheck and the replay
    share one ``BEGIN IMMEDIATE`` transaction, so SQLite's write lock --
    which spans threads and processes, in WAL mode too -- guarantees no
    other writer created anything in between. Returns False, having written
    nothing, when the database is not empty or the connection is busy.
    """

    statements = _declared_schema_statements()
    raw = engine.raw_connection()
    try:
        driver = raw.driver_connection
        if driver.in_transaction:
            return False
        cursor = driver.cursor()
        try:
            cursor.execute("BEGIN IMMEDIATE")
            try:
                empty = cursor.execute("SELECT COUNT(*) FROM sqlite_master").fetchone()[0] == 0
                if empty and cursor.execute("PRAGMA user_version").fetchone()[0] == 0:
                    for statement in statements:
                        cursor.execute(statement)
                    cursor.execute("COMMIT")
                    return True
                cursor.execute("ROLLBACK")
                return False
            except BaseException:
                if driver.in_transaction:
                    cursor.execute("ROLLBACK")
                raise
        finally:
            cursor.close()
    finally:
        raw.close()


def initialize_catalog_schema(engine: Engine) -> CatalogMeta:
    """Create or idempotently upgrade the v1 live catalog schema."""

    if engine.dialect.name != "sqlite":
        raise ValueError("catalogd requires a SQLite engine")

    table_names = set(inspect(engine).get_table_names())
    has_meta_table = catalog_meta.name in table_names
    with engine.connect() as connection:
        user_version = _user_version(connection)

    if has_meta_table:
        # Validate both markers before making any model-driven schema changes.
        with engine.connect() as connection:
            rows = connection.execute(
                select(
                    catalog_meta.c.singleton,
                    catalog_meta.c.catalog_id,
                    catalog_meta.c.schema_version,
                    catalog_meta.c.commit_seq,
                    catalog_meta.c.created_at,
                    catalog_meta.c.updated_at,
                )
            ).all()
        if len(rows) != 1:
            raise CatalogSchemaMismatchError(f"catalog_meta must contain exactly one row; found {len(rows)}")
        durable_version = rows[0].schema_version
        _decode_meta(rows[0], expected_schema_version=durable_version)
        if user_version != durable_version:
            raise CatalogSchemaMismatchError(
                f"PRAGMA user_version={user_version} does not match catalog metadata schema_version={durable_version}"
            )
        _migrate_catalog_schema(engine, from_version=durable_version)
        _initialize_fact_reducer_schema(engine)
    elif user_version != 0:
        raise CatalogSchemaMismatchError(f"PRAGMA user_version={user_version} is set but catalog_meta is missing")

    # The unlocked pre-check keeps existing catalogs off the write lock; the
    # replay rechecks under it.
    replayed = not table_names and user_version == 0 and _database_is_empty(engine) and _replay_declared_schema_if_empty(engine)
    if not replayed:
        _create_declared_schema(engine)
        _safe_additive_columns(engine, LiveBase.metadata)
        _safe_additive_columns(engine, CatalogBase.metadata)
        _safe_additive_columns(engine, _catalog_metadata)
        if has_meta_table:
            _reconcile_console_done_and_drop_user_state(engine)
            _reconcile_console_run_origins(engine)
            _reconcile_receipt_origins(engine)
        retire_abandoned_console_turns(engine)
        mirror_user_hides_from_catalog(engine)
        retire_cursor_transcript_twins(engine)
        _create_declared_indexes(engine, LiveBase.metadata)
        _create_declared_indexes(engine, CatalogBase.metadata)
        _create_declared_indexes(engine, _catalog_metadata)
        _drop_retired_at_trap_indexes(engine)
        _drop_retired_runner_tables(engine)
    _validate_fact_reducer_schema(engine)

    if not has_meta_table:
        now = datetime.now(UTC)
        new_catalog_id = str(uuid.uuid4())
        with engine.begin() as connection:
            connection.execute(
                catalog_meta.insert().values(
                    singleton=1,
                    catalog_id=new_catalog_id,
                    schema_version=CATALOG_SCHEMA_VERSION,
                    commit_seq=0,
                    created_at=now.isoformat(),
                    updated_at=now.isoformat(),
                    fact_reducer_generation=FACT_REDUCER_GENERATION,
                    console_done_generation=CONSOLE_DONE_GENERATION,
                    console_run_origin_generation=CONSOLE_RUN_ORIGIN_GENERATION,
                    receipt_origin_generation=RECEIPT_ORIGIN_GENERATION,
                )
            )
            connection.exec_driver_sql(f"PRAGMA user_version={CATALOG_SCHEMA_VERSION}")

    _reconcile_session_render_state(engine)
    _reconcile_vocabulary(engine)
    _initialize_storage_telemetry_accounting(engine)
    if has_meta_table:
        from zerg.catalogd.state_writer import backfill_live_session_state_from_fact_heads

        with engine.begin() as connection:
            backfill_live_session_state_from_fact_heads(connection)

    return read_catalog_meta(engine)


__all__ = [
    "CATALOG_SCHEMA_GENERATION",
    "CATALOG_SCHEMA_MIGRATIONS",
    "CATALOG_SCHEMA_VERSION",
    "CatalogMeta",
    "DeploymentActivation",
    "CatalogSchemaError",
    "CatalogSchemaMigrationError",
    "CatalogSchemaMismatchError",
    "catalog_meta",
    "storage_telemetry_counters",
    "create_catalog_engine",
    "initialize_catalog_schema",
    "read_catalog_meta",
    "read_deployment_activation",
]
