"""The archive tier purge removes every store and proves it by re-reading them."""

from __future__ import annotations

from uuid import uuid4

from zerg.services.archive_purge import purge_archive_sessions

from tests_lite._archive_tier_fixture import make_archive_tier


def test_per_session_purge_removes_every_archive_store_and_keeps_the_neighbour(tmp_path, monkeypatch):
    tier = make_archive_tier(tmp_path, monkeypatch)
    target, neighbour = uuid4(), uuid4()
    target_files = tier.seed_session(target, media_payload=b"png-only-target")
    neighbour_files = tier.seed_session(neighbour, media_payload=b"png-only-neighbour")
    before = tier.counts()
    assert before["sessions"] == 2 and before["events"] == 2 and before["media_objects"] == 2

    result = purge_archive_sessions({str(target)}, session_factory=tier.factory)

    assert result.verified_empty, (result.remaining, result.errors)
    assert result.rows_deleted["events"] == 1
    assert result.rows_deleted["source_lines"] == 1
    assert result.rows_deleted["archive_chunks"] == 1
    assert result.rows_deleted["sessions"] == 1
    assert result.media_blobs_deleted == 1
    assert result.chunk_directories_removed == 1
    assert result.attachment_directories_removed == 1
    for kind in ("chunk", "media", "attachment"):
        assert not target_files[kind].exists(), kind
        assert neighbour_files[kind].exists(), kind
    after = tier.counts()
    assert after == {"sessions": 1, "events": 1, "source_lines": 1, "archive_chunks": 1, "media_objects": 1, "media_refs": 1}


def test_media_shared_with_another_session_is_kept_and_reported(tmp_path, monkeypatch):
    tier = make_archive_tier(tmp_path, monkeypatch)
    target, neighbour = uuid4(), uuid4()
    files = tier.seed_session(target, media_payload=b"same-picture")
    tier.seed_session(neighbour, media_payload=b"same-picture")

    result = purge_archive_sessions({str(target)}, session_factory=tier.factory)

    assert result.media_blobs_retained_shared == 1
    assert result.media_blobs_deleted == 0
    assert files["media"].exists()


def test_whole_account_purge_leaves_nothing_including_orphans(tmp_path, monkeypatch):
    tier = make_archive_tier(tmp_path, monkeypatch)
    files = [tier.seed_session(uuid4(), media_payload=f"png-{n}".encode()) for n in range(3)]
    # An orphan: a chunk directory and attachment directory no table names.
    orphan_id = uuid4()
    orphan = tier.archive_root / "tenants" / "tenant-a" / "sessions" / str(orphan_id) / "chunks"
    orphan.mkdir(parents=True)
    (orphan / "stray.jsonl.zst").write_bytes(b"x")
    (tier.attachment_root / str(orphan_id)).mkdir()

    result = purge_archive_sessions(None, session_factory=tier.factory)

    assert result.verified_empty, (result.remaining, result.errors)
    assert tier.counts() == {"sessions": 0, "events": 0, "source_lines": 0, "archive_chunks": 0, "media_objects": 0, "media_refs": 0}
    assert not (tier.archive_root / "tenants").exists()
    assert list(tier.attachment_root.iterdir()) == []
    assert not any(path.exists() for session_files in files for path in session_files.values())
    assert not list(tier.media_root.rglob("*.bin"))


def test_a_purge_that_cannot_finish_says_what_is_left(tmp_path, monkeypatch):
    tier = make_archive_tier(tmp_path, monkeypatch)
    session_id = uuid4()
    tier.seed_session(session_id)

    def boom(*_a, **_k):
        raise OSError("disk went away")

    monkeypatch.setattr("zerg.services.archive_purge.shutil.rmtree", boom)
    result = purge_archive_sessions({str(session_id)}, session_factory=tier.factory)

    assert not result.verified_empty
    assert any("archive files purge failed" in error for error in result.errors)
    assert result.remaining.get("archive_chunk_directories") == 1


def test_purge_without_an_archive_database_is_an_empty_verified_tier(monkeypatch, tmp_path):
    """Hosted tenants have no retired database: the tier is empty, not an error."""

    from types import SimpleNamespace

    from zerg.services import archive_purge

    def no_default():
        raise ValueError("DATABASE_URL not set in environment")

    monkeypatch.setattr(archive_purge, "get_session_factory", no_default)
    monkeypatch.setattr(archive_purge, "get_settings", lambda: SimpleNamespace(archive_root=str(tmp_path / "archive")))
    monkeypatch.setenv("LONGHOUSE_ATTACHMENT_BLOB_ROOT", str(tmp_path / "attachments"))
    monkeypatch.setenv("LONGHOUSE_MEDIA_BLOB_ROOT", str(tmp_path / "media"))

    for ids in (None, ["s1"]):
        result = archive_purge.purge_archive_sessions(ids)
        assert result.errors == []
        assert result.verified_empty
