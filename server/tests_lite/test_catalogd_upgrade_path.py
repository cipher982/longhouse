"""A catalog the last release created opens and serves under the current catalogd.

Catalog schema changes ship at startup, additively, while CATALOG_SCHEMA_VERSION
stays pinned (schema.py), so no version bump or migration test marks the moment
an upgrade can break. Dogfood was the only place a new build ever met a catalog
an older build had written. This replays the dump of a catalog the previous
release's own catalogd created and wrote envelopes into
(fixtures/catalog_upgrade/<tag>.sql, written by
scripts/qa/catalog-upgrade-fixture.py after each release), starts the current
catalogd on it, and reads and writes through the RPC routes the Runtime Host
uses.
"""

from __future__ import annotations

import importlib.util
import sqlite3
from pathlib import Path
from uuid import uuid4

import pytest

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon

FIXTURES = Path(__file__).parent / "fixtures" / "catalog_upgrade"


def _load_seed():
    spec = importlib.util.spec_from_file_location("catalog_upgrade_seed", FIXTURES / "seed.py")
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


seed = _load_seed()
RELEASE_DUMPS = sorted(FIXTURES.glob("v*.sql"))


def test_a_released_catalog_is_checked_in() -> None:
    assert RELEASE_DUMPS, "run scripts/qa/catalog-upgrade-fixture.py: no released catalog to upgrade from"


@pytest.fixture
def root():
    # AF_UNIX socket paths are short, and catalogd wants a private parent.
    path = Path("/tmp") / f"lhcu-{uuid4().hex[:12]}"
    path.mkdir(mode=0o700)
    yield path
    for child in path.iterdir():
        child.unlink(missing_ok=True)
    path.rmdir()


def _timeline_params() -> dict:
    return {
        "owner_id": "42",
        "before_last_activity_at": None,
        "before_session_id": None,
        "project": None,
        "provider": None,
        "include_test": False,
        "limit": 10,
    }


@pytest.mark.asyncio
@pytest.mark.parametrize("dump", RELEASE_DUMPS, ids=lambda path: path.stem)
async def test_a_released_catalog_opens_and_serves_reads_and_writes(dump: Path, root: Path) -> None:
    database = root / "live.db"
    connection = sqlite3.connect(database)
    connection.executescript(dump.read_text())
    connection.close()

    daemon = CatalogDaemon(database_path=database, socket_path=root / "catalogd.sock")
    meta = await daemon.start()
    client = CatalogClient(root / "catalogd.sock", default_timeout_seconds=15.0)
    try:
        assert meta.schema_version == CATALOG_SCHEMA_VERSION
        assert (await client.call("ping.v2"))["ready"] is True

        # Reads of what the release wrote.
        timeline = await client.call("storage.session.timeline.list.v2", _timeline_params())
        assert str(seed.READY_SESSION) in {row["session_id"] for row in timeline["sessions"]}
        detail = await client.call("storage.session.read.v2", {"session_id": str(seed.READY_SESSION)})
        assert detail["found"] is True
        assert detail["session"]["session_id"] == str(seed.READY_SESSION)
        manifest = await client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(seed.READY_SESSION), "owner_id": "42", "after_source_key": None, "limit": 10},
        )
        assert len(manifest["objects"]) == 2

        # A resend of an envelope the release committed is an exact replay, not a conflict.
        replay = await client.call("storage.raw_object.commit.v2", seed.raw_params(**seed.SEEDED[0]))
        assert replay["created"] is False and replay["exact_replay"] is True

        # The next envelope of the release's session, and a new one of its pending session.
        appended = await client.call(
            "storage.raw_object.commit.v2",
            seed.raw_params(session_id=seed.READY_SESSION, epoch=seed.READY_EPOCH, position=2, render=True),
        )
        assert appended["created"] is True
        assert appended["receipt"]["render_state"] == "ready"
        continued = await client.call(
            "storage.raw_object.commit.v2",
            seed.raw_params(session_id=seed.PENDING_SESSION, epoch=seed.PENDING_EPOCH, position=1, render=False),
        )
        assert continued["created"] is True

        manifest = await client.call(
            "storage.session.raw_manifest.v2",
            {"session_id": str(seed.READY_SESSION), "owner_id": "42", "after_source_key": None, "limit": 10},
        )
        assert len(manifest["objects"]) == 3
    finally:
        await client.close()
        await daemon.close()


def test_console_done_and_user_state_drop_migration(tmp_path: Path) -> None:
    """Upgrading a pre-migration catalog reconciles done_at, hides archived/snoozed, and drops user_state."""
    from datetime import UTC
    from datetime import datetime
    from datetime import timedelta

    from sqlalchemy import inspect

    from zerg.catalogd.models import CatalogBase
    from zerg.catalogd.schema import CONSOLE_DONE_GENERATION
    from zerg.catalogd.schema import create_catalog_engine
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.models.live_store import LiveBase

    dump = FIXTURES / "v0.1.85.sql"
    database = tmp_path / "upgrade-console-done.db"
    now = datetime.now(UTC).replace(microsecond=0)
    recent_at = (now - timedelta(days=5)).isoformat()
    stale_at = (now - timedelta(days=45)).isoformat()
    earlier_read_at = (now - timedelta(days=6)).isoformat()
    later_read_at = (now - timedelta(days=4)).isoformat()

    ids = {
        "archived_console": str(uuid4()),
        "snoozed_storage": str(uuid4()),
        "unified_web_unread": str(uuid4()),
        "unified_oneshot_unread": str(uuid4()),
        "live_control_web": str(uuid4()),
        "stale_unread_console": str(uuid4()),
        "read_recent_console": str(uuid4()),
        "active_turn_console": str(uuid4()),
        "historical_shadow": str(uuid4()),
    }

    conn = sqlite3.connect(database)
    try:
        conn.executescript(dump.read_text())

        def insert_catalog(
            sid: str,
            *,
            origin_kind: str | None = None,
            launch_surface: str | None = None,
            user_state: str = "active",
            last_console_result_at: str | None = None,
            last_read_at: str | None = None,
            hidden_from_default: int = 0,
            with_card: bool = False,
        ) -> None:
            conn.execute(
                """
                INSERT INTO live_session_catalog (
                    session_id, provider, environment, started_at, last_activity_at,
                    user_messages, assistant_messages, tool_calls,
                    user_state, last_console_result_at, last_read_at,
                    origin_kind, hidden_from_default_timeline, user_hidden_from_timeline,
                    launch_surface, created_at, updated_at
                ) VALUES (?, 'codex', 'production', ?, ?, 1, 1, 0, ?, ?, ?, ?, ?, 0, ?, ?, ?)
                """,
                (
                    sid,
                    recent_at,
                    recent_at,
                    user_state,
                    last_console_result_at,
                    last_read_at,
                    origin_kind,
                    hidden_from_default,
                    launch_surface,
                    recent_at,
                    recent_at,
                ),
            )
            if with_card:
                conn.execute(
                    """
                    INSERT INTO live_timeline_cards (
                        session_id, provider, environment, started_at, last_activity_at,
                        user_messages, assistant_messages, tool_calls,
                        hidden_from_default_timeline, user_hidden_from_timeline,
                        parser_revision, updated_at
                    ) VALUES (?, 'codex', 'production', ?, ?, 1, 1, 0, ?, 0, 'test', ?)
                    """,
                    (sid, recent_at, recent_at, hidden_from_default, recent_at),
                )

        # 1. Archived Console row -> hidden + done_at backfilled (even though recent & unread).
        insert_catalog(
            ids["archived_console"],
            origin_kind="console",
            user_state="archived",
            last_console_result_at=recent_at,
            with_card=True,
        )
        # 2. Snoozed storage row -> user_hidden_from_timeline=1 on sessions.
        conn.execute(
            """
            INSERT INTO sessions (
                session_id, tenant_id, owner_id, provider, environment, machine_id,
                started_at, last_activity_at, user_messages, assistant_messages, tool_calls,
                raw_state, render_state, media_state, user_state,
                last_console_result_at, last_read_at,
                commit_seq, created_at, updated_at
            ) VALUES (?, 'default', '42', 'claude', 'local', 'cinder', ?, ?, 1, 1, 0,
                      'durable', 'ready', 'complete', 'snoozed', ?, ?, 10, ?, ?)
            """,
            (ids["snoozed_storage"], recent_at, recent_at, recent_at, earlier_read_at, recent_at, recent_at),
        )
        # 3. NULL origin_kind + launch_surface='web' (no live_control) -> unified to 'console', stays open (done_at NULL).
        insert_catalog(
            ids["unified_web_unread"],
            origin_kind=None,
            launch_surface="web",
            last_console_result_at=recent_at,
            last_read_at=earlier_read_at,
        )
        # 4. NULL origin_kind + one_shot launch attempt -> unified to 'console', stays open (done_at NULL).
        insert_catalog(
            ids["unified_oneshot_unread"],
            origin_kind=None,
            last_console_result_at=recent_at,
        )
        conn.execute(
            """
            INSERT INTO live_session_launch_attempts (
                session_id, provider, owner_id, execution_lifetime, state, created_at, updated_at
            ) VALUES (?, 'codex', 42, 'one_shot', 'confirmed', ?, ?)
            """,
            (ids["unified_oneshot_unread"], recent_at, recent_at),
        )
        # 5. NULL origin_kind + launch_surface='web' WITH live_control attempt -> stays non-console, gets done_at.
        insert_catalog(
            ids["live_control_web"],
            origin_kind=None,
            launch_surface="web",
            last_console_result_at=recent_at,
        )
        conn.execute(
            """
            INSERT INTO live_session_launch_attempts (
                session_id, provider, owner_id, execution_lifetime, state, created_at, updated_at
            ) VALUES (?, 'codex', 42, 'live_control', 'confirmed', ?, ?)
            """,
            (ids["live_control_web"], recent_at, recent_at),
        )
        # 6. >30d unread Console row -> gets done_at.
        insert_catalog(
            ids["stale_unread_console"],
            origin_kind="console",
            last_console_result_at=stale_at,
        )
        # 7. Recent already-read Console row -> gets done_at.
        insert_catalog(
            ids["read_recent_console"],
            origin_kind="console",
            last_console_result_at=recent_at,
            last_read_at=later_read_at,
        )
        # 8. Active-turn Console row (no result yet) -> stays open (done_at IS NULL).
        insert_catalog(
            ids["active_turn_console"],
            origin_kind="console",
            last_console_result_at=None,
        )
        conn.execute(
            """
            INSERT INTO live_console_turns (
                id, session_id, thread_id, receipt_id, state, provider, device_id, cwd, created_at, updated_at
            ) VALUES (?, ?, ?, ?, 'active', 'codex', 'cinder', '/workspace', ?, ?)
            """,
            # Advanced just now: a turn untouched for a day is retired at startup.
            (str(uuid4()), ids["active_turn_console"], str(uuid4()), str(uuid4()), now.isoformat(), now.isoformat()),
        )
        # 9. Historical non-Console row -> gets done_at.
        insert_catalog(
            ids["historical_shadow"],
            origin_kind="shadow",
        )
        conn.commit()
    finally:
        conn.close()

    engine = create_catalog_engine(database)
    try:
        initialize_catalog_schema(engine)
        # Running a second time must be a clean no-op.
        initialize_catalog_schema(engine)

        inspector = inspect(engine)
        cat_cols = {col["name"] for col in inspector.get_columns("live_session_catalog")}
        assert "done_at" in cat_cols
        assert "user_state" not in cat_cols
        assert "user_state_at" not in cat_cols

        st_cols = {col["name"] for col in inspector.get_columns("sessions")}
        assert "user_state" not in st_cols
        assert "last_console_result_at" not in st_cols
        assert "last_console_result_outcome" not in st_cols
        assert "last_read_at" not in st_cols

        # Declared indexes on both tables were rebuilt after dropping legacy columns.
        for table_name, declared in (
            ("live_session_catalog", LiveBase.metadata.tables["live_session_catalog"]),
            ("sessions", CatalogBase.metadata.tables["sessions"]),
        ):
            live_indexes = {idx["name"] for idx in inspector.get_indexes(table_name)}
            declared_indexes = {idx.name for idx in declared.indexes}
            assert declared_indexes <= live_indexes

        with engine.connect() as connection:
            marker = connection.exec_driver_sql("SELECT console_done_generation FROM catalog_meta WHERE singleton = 1").scalar_one()
            assert marker == CONSOLE_DONE_GENERATION

            rows = {
                row["session_id"]: dict(row)
                for row in connection.exec_driver_sql(
                    "SELECT session_id, origin_kind, user_hidden_from_timeline, done_at FROM live_session_catalog"
                ).mappings()
            }
            card_hidden = connection.exec_driver_sql(
                "SELECT user_hidden_from_timeline FROM live_timeline_cards WHERE session_id = ?",
                (ids["archived_console"],),
            ).scalar_one()
            storage_hidden = connection.exec_driver_sql(
                "SELECT user_hidden_from_timeline FROM sessions WHERE session_id = ?",
                (ids["snoozed_storage"],),
            ).scalar_one()

        assert rows[ids["archived_console"]]["user_hidden_from_timeline"] == 1
        assert rows[ids["archived_console"]]["done_at"] is not None
        assert card_hidden == 1
        assert storage_hidden == 1

        assert rows[ids["unified_web_unread"]]["origin_kind"] == "console"
        assert rows[ids["unified_web_unread"]]["done_at"] is None
        assert rows[ids["unified_oneshot_unread"]]["origin_kind"] == "console"
        assert rows[ids["unified_oneshot_unread"]]["done_at"] is None
        assert rows[ids["live_control_web"]]["origin_kind"] is None
        assert rows[ids["live_control_web"]]["done_at"] is not None

        assert rows[ids["stale_unread_console"]]["done_at"] is not None
        assert rows[ids["read_recent_console"]]["done_at"] is not None
        assert rows[ids["active_turn_console"]]["done_at"] is None
        assert rows[ids["historical_shadow"]]["done_at"] is not None
    finally:
        engine.dispose()
