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
from zerg.catalogd.server import CatalogDaemon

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
