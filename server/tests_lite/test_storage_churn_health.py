"""Storage churn tripwire: a source shipped again from the start too often, or too much raw retired in a day."""

from __future__ import annotations

import hashlib
import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import uuid4

import pytest
from sqlalchemy import text

from tests_lite.test_catalogd_storage_v2 import _catalog_client
from tests_lite.test_catalogd_storage_v2 import daemon_paths  # noqa: F401
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.store_mixins.storage import CHURN_RETIRED_RAW_BYTES_PER_DAY
from zerg.catalogd.store_mixins.storage import CHURN_SOURCE_REPLACEMENTS_PER_HOUR
from zerg.services import render_reclaim

NOW = datetime(2026, 12, 10, 12, 0, tzinfo=UTC)


def _replaced_epoch(connection, *, source: str, closed_at: datetime, provider: str = "claude", raw_bytes: int = 0) -> None:
    epoch = str(uuid4())
    connection.execute(
        text(
            "INSERT INTO source_epochs (source_epoch, tenant_id, machine_id, provider, opaque_source_id, range_kind, state,"
            " commit_seq, opened_at, closed_at, close_reason, created_at, updated_at)"
            " VALUES (:e, 't', 'cinder', :p, :s, 'byte_offset', 'closed', 1, :o, :c, 'replaced', :o, :c)"
        ),
        {"e": epoch, "p": provider, "s": source, "o": closed_at - timedelta(seconds=30), "c": closed_at},
    )
    if raw_bytes:
        digest = hashlib.sha256(epoch.encode()).hexdigest()
        connection.execute(
            text(
                "INSERT INTO raw_objects (envelope_id, tenant_id, session_id, machine_id, provider, opaque_source_id, source_epoch,"
                " range_kind, range_start, range_end, record_count, record_hashes_hash, object_hash, payload_hash,"
                " compressed_hash, object_path, uncompressed_size, compressed_size, commit_seq, sealed_at, created_at, retired_at)"
                " VALUES (:d, 't', :session, 'cinder', :p, :s, :e, 'byte_offset', '0', '1', 1, :d, :d, :d, :d, :path,"
                " :size, :size, 1, :c, :c, :c)"
            ),
            {
                "d": digest,
                "session": str(uuid4()),
                "p": provider,
                "s": source,
                "e": epoch,
                "path": f"raw/v2/{digest[:2]}/{digest}.zst",
                "size": raw_bytes,
                "c": closed_at,
            },
        )


def _store(tmp_path):
    engine = create_catalog_engine(tmp_path / "live.db")
    initialize_catalog_schema(engine)
    return engine, CatalogStore(engine)


def test_quiet_sources_are_ok(tmp_path):
    engine, store = _store(tmp_path)
    with engine.begin() as connection:
        for index in range(CHURN_SOURCE_REPLACEMENTS_PER_HOUR):
            _replaced_epoch(connection, source="steady", closed_at=NOW - timedelta(minutes=5 * index), raw_bytes=1000)
        # Old churn falls outside both windows.
        for index in range(50):
            _replaced_epoch(connection, source="last-week", closed_at=NOW - timedelta(days=3, minutes=index))

    health = store.read_storage_churn_health(now=NOW)

    assert health["ok"] is True
    assert health["max_source_replacements_last_hour"] == CHURN_SOURCE_REPLACEMENTS_PER_HOUR
    assert health["storming_sources"] == []
    assert health["retired_raw_bytes_last_day"] == {"claude": 1000 * CHURN_SOURCE_REPLACEMENTS_PER_HOUR}


def test_one_source_shipped_again_too_often_is_named(tmp_path):
    engine, store = _store(tmp_path)
    with engine.begin() as connection:
        for index in range(CHURN_SOURCE_REPLACEMENTS_PER_HOUR + 1):
            _replaced_epoch(connection, source="storm", provider="antigravity", closed_at=NOW - timedelta(minutes=index))
        _replaced_epoch(connection, source="calm", closed_at=NOW - timedelta(minutes=1))

    health = store.read_storage_churn_health(now=NOW)

    assert health["ok"] is False
    assert health["storming_sources"] == [
        {
            "machine_id": "cinder",
            "provider": "antigravity",
            "opaque_source_id": "storm",
            "replacements": CHURN_SOURCE_REPLACEMENTS_PER_HOUR + 1,
        }
    ]
    assert health["replacements_last_hour"] == {"antigravity": CHURN_SOURCE_REPLACEMENTS_PER_HOUR + 1, "claude": 1}


def test_too_much_raw_retired_in_a_day_fails(tmp_path):
    engine, store = _store(tmp_path)
    with engine.begin() as connection:
        for index in range(3):
            _replaced_epoch(
                connection,
                source=f"cursor-{index}",
                provider="cursor",
                closed_at=NOW - timedelta(hours=2 + index),
                raw_bytes=CHURN_RETIRED_RAW_BYTES_PER_DAY // 2,
            )

    health = store.read_storage_churn_health(now=NOW)

    assert health["ok"] is False
    assert health["storming_sources"] == []
    assert health["retired_raw_bytes_last_day_total"] == 3 * (CHURN_RETIRED_RAW_BYTES_PER_DAY // 2)
    assert health["replacements_last_day"] == {"cursor": 3}


@pytest.mark.asyncio
async def test_churn_health_is_served_over_rpc(daemon_paths):  # noqa: F811
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = _catalog_client(socket_path)
    try:
        health = await client.call("storage.churn.health.v2", {})
    finally:
        await client.close()
        await daemon.close()
    assert health["ok"] is True
    assert health["storming_sources"] == []


@pytest.mark.asyncio
async def test_reclaim_pass_records_when_it_finished(tmp_path, monkeypatch):
    calls = []

    async def fake_reclaim(_catalog, _store, *, retired_before, max_rows):
        calls.append(("reclaim", retired_before, max_rows))
        return {"rows_deleted": 0}

    async def fake_sweep(_catalog, _store, *, root):
        calls.append(("sweep", root))
        return {"files_deleted": 0}

    monkeypatch.setattr(render_reclaim, "reclaim_retired_render", fake_reclaim)
    monkeypatch.setattr(render_reclaim, "sweep_orphan_render_files", fake_sweep)
    assert render_reclaim._last_pass(tmp_path) is None

    result = await render_reclaim.run_render_reclaim_pass(object(), tmp_path)

    assert [call[0] for call in calls] == ["reclaim", "sweep"]
    assert calls[0][2] is None
    marker = json.loads((tmp_path / ".render-reclaim.json").read_text())
    assert marker["finished_at"] == result["finished_at"]
    assert render_reclaim._last_pass(tmp_path) == datetime.fromisoformat(result["finished_at"])
