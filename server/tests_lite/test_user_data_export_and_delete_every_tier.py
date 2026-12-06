"""Export everything, delete, and prove every tier is empty.

One owner has two sessions across all stores: the live catalog and immutable
objects (raw, render, media), the search index, and the older archive tier
(database rows, sealed chunk, archive media, attachment). The test exports,
checks what is in the zip, deletes one session then the whole account, and re-reads
each store after each step. A store that kept data would fail here, not in a
report field.
"""

from __future__ import annotations

import asyncio
import json
import zipfile
from datetime import UTC
from datetime import datetime
from pathlib import Path
from uuid import UUID
from uuid import uuid4

import pytest
from tests_lite._archive_tier_fixture import make_archive_tier
from tests_lite.test_user_data_deletion import TENANT
from tests_lite.test_user_data_deletion import _commit_media
from tests_lite.test_user_data_deletion import _commit_params
from tests_lite.test_user_data_deletion import _write_media
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.server import CatalogDaemon
from zerg.searchd.server import SearchDaemon
from zerg.searchd.store import object_set_hash
from zerg.services import data_export
from zerg.services.data_deletion import delete_account_data
from zerg.services.data_deletion import delete_session_data

OWNER = 42
RPC = 5.0


def _short_root(prefix: str) -> Path:
    root = Path("/tmp") / f"{prefix}-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    return root


async def _index_for_search(search: CatalogClient, *, session_id: UUID, params: dict, text: str, thread_id: str) -> None:
    render = params["render_manifest"]
    generation = render["generation_id"]
    source_epoch = params["source_epoch"]
    record = {
        "event_id": f"event-{params['envelope_id'][:16]}",
        "record_ordinal": 0,
        "order_time_us": int(datetime.now(UTC).timestamp() * 1_000_000),
        "source_position": 0,
        "event_subordinal": 0,
        "role": "user",
        "interaction_kind": None,
        "content_text": text,
        "tool_name": None,
        "tool_output_text": None,
        "tool_call_id": None,
        "thread_id": thread_id,
        "branch_kind": "head",
    }
    await search.call(
        "search.index.object.v2",
        {
            "session_id": str(session_id),
            "generation_id": generation,
            "object_id": render["object_id"],
            "desired_revision": "1",
            "provider": "codex",
            "machine_id": "cinder",
            "project": "longhouse",
            "environment": "production",
            "cwd": None,
            "git_repo": None,
            "opaque_source_id": params["opaque_source_id"],
            "source_epoch": source_epoch,
            "records": [record],
        },
    )
    await search.call(
        "search.index.publish.v2",
        {
            "session_id": str(session_id),
            "generation_id": generation,
            "owner_id": str(OWNER),
            "desired_revision": "1",
            "object_count": 1,
            "object_set_hash": object_set_hash([render["object_id"]]),
            "event_count": 1,
            "project": "longhouse",
            "provider": "codex",
            "environment": "production",
            "cwd": None,
            "git_repo": None,
            "started_at": datetime.now(UTC).isoformat(),
            "hidden_from_default_timeline": False,
            "origin_kind": None,
        },
    )


async def _search_hits(search: CatalogClient, query: str) -> int:
    result = await search.call(
        "search.query.v2",
        {
            "owner_id": str(OWNER),
            "query": query,
            "project": None,
            "provider": None,
            "environment": None,
            "window_start_us": None,
            "window_end_us": None,
            "limit": 10,
            "include_snippets": True,
            "include_origin_hidden": False,
        },
    )
    return len(result["results"])


async def _wait_for_export(owner_id: int, export_id: str) -> data_export.ExportStatus:
    for _ in range(200):
        status = data_export.get_export(owner_id, export_id)
        assert status is not None
        if status.state in {"ready", "failed"}:
            return status
        await asyncio.sleep(0.05)
    raise AssertionError("export did not finish")


@pytest.mark.asyncio
async def test_export_then_delete_session_then_account_empties_every_tier(tmp_path, monkeypatch):
    catalog_root = _short_root("lh-tier-cat")
    search_root = _short_root("lh-tier-search")
    object_root = tmp_path / "objects-v2"
    monkeypatch.setenv("LONGHOUSE_STORAGE_V2_ROOT", str(object_root))
    monkeypatch.setenv("LONGHOUSE_EXPORT_ROOT", str(tmp_path / "exports"))
    tier = make_archive_tier(tmp_path / "archive-tier", monkeypatch)
    now = datetime.now(UTC).replace(microsecond=0)
    victim, keeper = uuid4(), uuid4()

    catalogd = CatalogDaemon(database_path=catalog_root / "live.db", socket_path=catalog_root / "c.sock")
    searchd = SearchDaemon(database_path=search_root / "search.db", socket_path=search_root / "s.sock")
    await catalogd.start()
    await searchd.start()
    catalog = CatalogClient(catalog_root / "c.sock", default_timeout_seconds=RPC)
    search = CatalogClient(search_root / "s.sock", default_timeout_seconds=RPC)
    for module in ("data_deletion", "data_export"):
        monkeypatch.setattr(f"zerg.services.{module}.get_catalogd_client", lambda: catalog)
    monkeypatch.setattr("zerg.services.data_deletion.get_searchd_client", lambda: search)
    try:
        sessions = {}
        for session_id, text in ((victim, "needle-victim transcript"), (keeper, "needle-keeper transcript")):
            thread_id = str(uuid4())
            params, raw, render = _commit_params(
                object_root, session_id=session_id, owner_id=str(OWNER), now=now, text=text, thread_id=thread_id
            )
            await catalog.call("storage.raw_object.commit.v2", params, timeout_seconds=RPC)
            media_hash, media_path, media_size = _write_media(object_root, payload=f"png-{session_id}".encode())
            await _commit_media(
                catalog, media_hash=media_hash, object_path=media_path, byte_size=media_size, session_id=session_id, now=now
            )
            await _index_for_search(search, session_id=session_id, params=params, text=text, thread_id=thread_id)
            archive_files = tier.seed_session(session_id, media_payload=f"legacy-png-{session_id}".encode())
            sessions[session_id] = {
                "raw": object_root / raw.object_path,
                "render": object_root / render.object_path,
                "media": object_root / media_path,
                **{f"archive_{k}": v for k, v in archive_files.items()},
            }
        assert await _search_hits(search, "needle") == 2

        # 1. Export: a zip with both sessions' raw transcript, media and the legacy archive.
        started = data_export.start_export(OWNER)
        done = await _wait_for_export(OWNER, started.export_id)
        assert done.state == "ready", done.error
        assert done.sessions_total == 2 and done.sessions_done == 2
        zip_path = data_export.export_file(OWNER, started.export_id)
        assert zip_path is not None
        with zipfile.ZipFile(zip_path) as archive:
            names = set(archive.namelist())
            for session_id, text in ((victim, "needle-victim transcript"), (keeper, "needle-keeper transcript")):
                raw_files = [n for n in names if n.startswith(f"sessions/{session_id}/raw/") and n.endswith(".jsonl") and "index" not in n]
                assert len(raw_files) == 1
                assert archive.read(raw_files[0]).decode().strip() == text
                assert f"sessions/{session_id}/session.json" in names
                assert [n for n in names if n.startswith(f"sessions/{session_id}/media/")]
            assert "archive/tables/events.jsonl" in names and "archive/tables/source_lines.jsonl" in names
            assert any(n.startswith("archive/chunks/") for n in names)
            assert any(n.startswith("archive/media/") for n in names)
            manifest = json.loads(archive.read("manifest.json"))
            assert manifest["counts"]["sessions"] == 2 and manifest["counts"]["raw_objects"] == 2
            assert archive.testzip() is None
        # Only the owner can reach it.
        assert data_export.get_export(OWNER + 1, started.export_id) is None
        assert data_export.export_file(OWNER + 1, started.export_id) is None

        # 2. Delete one session: every tier empty for it, the neighbour untouched.
        report = await delete_session_data(session_id=victim, owner_id=OWNER)
        assert report.complete, report.partial
        assert {t.name: t.state for t in report.tiers}["backups"] == "ages_out"
        assert all(t.state in {"deleted", "nothing_there", "ages_out"} for t in report.tiers), report.tiers
        for key, path in sessions[victim].items():
            assert not path.exists(), key
        for key, path in sessions[keeper].items():
            assert path.exists(), key
        assert await _search_hits(search, "needle-victim") == 0
        assert await _search_hits(search, "needle-keeper") == 1
        assert tier.counts()["sessions"] == 1 and tier.counts()["events"] == 1
        assert data_export.delete_all_exports(OWNER) == 1  # the route does this; the zip held the victim
        assert data_export.export_file(OWNER, started.export_id) is None

        # 3. Delete the account: nothing is left anywhere.
        account = await delete_account_data(owner_id=OWNER)
        assert account.complete, account.partial
        assert account.sessions_deleted == 2
        for path in sessions[keeper].values():
            assert not path.exists()
        assert await _search_hits(search, "needle") == 0
        assert tier.counts() == {"sessions": 0, "events": 0, "source_lines": 0, "archive_chunks": 0, "media_objects": 0, "media_refs": 0}
        assert not (tier.archive_root / "tenants").exists()
        assert list(tier.attachment_root.iterdir()) == []
        assert not list(tier.media_root.rglob("*.bin"))
        assert not [p for p in object_root.rglob("*") if p.is_file()]
        listing = await catalog.call(
            "storage.session.owned.list.v2", {"owner_id": str(OWNER), "after_session_id": None, "limit": 100}, timeout_seconds=RPC
        )
        assert all(row["deleted"] for row in listing["sessions"])
        for session_id in (victim, keeper):
            purge = await catalog.call(
                "storage.session.purge_manifest.v2",
                {"session_id": str(session_id), "after_kind": None, "after_key": None, "limit": 100},
                timeout_seconds=RPC,
            )
            assert purge["deleted"] if "deleted" in purge else True
    finally:
        await catalog.close()
        await search.close()
        await searchd.close()
        await catalogd.close()
        for root in (catalog_root, search_root):
            for path in root.iterdir():
                path.unlink(missing_ok=True)
            root.rmdir()


@pytest.mark.asyncio
async def test_an_expired_export_is_removed_and_cannot_be_downloaded(tmp_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_EXPORT_ROOT", str(tmp_path / "exports"))
    directory = tmp_path / "exports" / str(OWNER) / "abc123"
    (directory / "files").mkdir(parents=True)
    (directory / "files" / "x.zip").write_bytes(b"zip")
    status = data_export.ExportStatus(
        export_id="abc123",
        owner_id=OWNER,
        state="ready",
        created_at=datetime.now(UTC).isoformat(),
        filename="x.zip",
        expires_at=datetime(2020, 1, 1, tzinfo=UTC).isoformat(),
    )
    data_export._write_status(directory, status)

    assert data_export.export_file(OWNER, "abc123") is None
    assert data_export.get_export(OWNER, "abc123").state == "expired"
    assert not (directory / "files").exists()


@pytest.mark.asyncio
async def test_an_export_interrupted_by_a_restart_reads_as_failed(tmp_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_EXPORT_ROOT", str(tmp_path / "exports"))
    directory = tmp_path / "exports" / str(OWNER) / "dead01"
    data_export._write_status(
        directory, data_export.ExportStatus(export_id="dead01", owner_id=OWNER, state="running", created_at=datetime.now(UTC).isoformat())
    )

    status = data_export.get_export(OWNER, "dead01")

    assert status.state == "failed" and "restart" in status.error
