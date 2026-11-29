from __future__ import annotations

import base64
import gzip
import hashlib
import os
from datetime import UTC
from datetime import datetime
from types import SimpleNamespace
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.services.session_archive import build_storage_v2_archive_bundle
from zerg.services.session_archive import build_storage_v2_archive_manifest


class _Catalog:
    def __init__(self, session_id):
        self.session_id = session_id

    async def call(self, method, params):
        if method == "storage.session.read.v2":
            return {
                "session": {
                    "session_id": str(self.session_id),
                    "owner_id": "1",
                    "provider": "claude",
                    "machine_id": "cinder",
                    "project": "longhouse",
                    "cwd": "/repo",
                    "git_repo": None,
                    "git_branch": "main",
                    "started_at": "2026-07-13T00:00:00Z",
                    "ended_at": None,
                    "last_activity_at": "2026-07-13T00:01:00Z",
                    "summary_title": "Archive test",
                    "transcript_revision": "2",
                }
            }
        if method == "session.read.v2":
            return {
                "observed_at": "2026-07-13T00:02:00Z",
                "facts": {
                    "catalog": {"summary": "summary", "summary_revision": 3, "device_name": "Cinder"},
                    "connections": [{"control_plane": "claude_channel_bridge"}],
                    "provider_alias": "provider-session",
                },
            }
        if method == "storage.session.raw_manifest.v2":
            assert params["after_source_key"] is None
            return {
                "objects": [
                    {
                        "machine_id": "cinder",
                        "provider": "claude",
                        "opaque_source_id": "source",
                        "source_epoch": str(uuid4()),
                        "range_start": 0,
                        "envelope_id": "a" * 64,
                        "object_path": "raw/v2/object.zst",
                        "object_hash": "b" * 64,
                        "tenant_id": "tenant-archive",
                    }
                ],
                "objects_truncated": False,
            }
        raise AssertionError(method)


class _Workers:
    def __init__(self, session_id):
        self.session_id = session_id

    async def read_many(self, items, **_kwargs):
        return [await self.read(*item) for item in items]

    async def read(self, object_path, object_hash, tenant_id):
        assert object_path == "raw/v2/object.zst"
        assert tenant_id == "tenant-archive"
        assert object_hash == "b" * 64
        records = (SimpleNamespace(data=b'{"one":1}'), SimpleNamespace(data=b'{"two":2}\n'))
        return SimpleNamespace(
            envelope_id="a" * 64,
            spec=SimpleNamespace(session_id=self.session_id, records=records),
        )


@pytest.mark.asyncio
async def test_storage_v2_archive_bundle_reads_catalog_and_exact_raw_objects(monkeypatch):
    session_id = uuid4()
    projected = SimpleNamespace(
        thread_root_session_id=str(session_id),
        continued_from_session_id=None,
        continuation_kind=None,
        origin_label="On this Mac",
        session_state=SimpleNamespace(mode="helm"),
        is_sidechain=False,
    )
    monkeypatch.setattr("zerg.services.session_archive.get_catalogd_client", lambda: _Catalog(session_id))
    monkeypatch.setattr("zerg.services.session_archive.get_raw_object_worker_pool", lambda: _Workers(session_id))
    monkeypatch.setattr("zerg.services.session_archive.project_catalog_session_facts", lambda facts, observed_at: projected)

    bundle = await build_storage_v2_archive_bundle(session_id=session_id, owner_id=1)

    assert bundle is not None
    raw = gzip.decompress(base64.b64decode(bundle.archive.jsonl_b64_gzip))
    assert raw == b'{"one":1}\n{"two":2}\n'
    assert bundle.archive.sha256 == hashlib.sha256(raw).hexdigest()
    assert bundle.session.transcript_revision == 2
    assert bundle.session.provider_session_id == "provider-session"
    assert bundle.session.managed_transport == "claude_channel_bridge"


def test_storage_v2_archive_manifest_preserves_revision_and_sidechain(monkeypatch):
    session_id = str(uuid4())
    projected = SimpleNamespace(
        id=session_id,
        started_at=datetime(2026, 7, 13, tzinfo=UTC),
        last_activity_at=datetime(2026, 7, 13, 0, 1, tzinfo=UTC),
        provider="codex",
        project="longhouse",
        is_sidechain=True,
    )
    monkeypatch.setattr("zerg.services.session_archive.project_catalog_session_facts", lambda facts, observed_at: projected)
    snapshot = {
        "observed_at": "2026-07-13T00:02:00Z",
        "total": 1,
        "rows": [{"facts": {"catalog": {"transcript_revision": 42}}}],
    }

    manifest = build_storage_v2_archive_manifest(snapshot)

    assert manifest.total == 1
    assert manifest.sessions[0].id == session_id
    assert manifest.sessions[0].transcript_revision == 42
    assert manifest.sessions[0].is_sidechain is True


def test_archive_bundle_reads_a_long_session_in_few_round_trips(monkeypatch):
    """A 300-object session: two manifest calls and a handful of worker round trips, same bytes.

    One descriptor page of 8 and one worker round trip per object made the
    dogfood session's bundle (10.9k objects) take 18-30 s.
    """

    import collections
    import uuid
    from datetime import timedelta

    from tests_lite import live_catalog_harness
    from zerg.catalogd.client import CatalogClient
    from zerg.services import raw_object_workers

    counter = iter(range(1, 1_000_000))
    # Increasing ids keep source order (by source epoch) equal to commit order.
    monkeypatch.setattr(live_catalog_harness, "uuid4", lambda: uuid.UUID(int=next(counter)))
    counts: collections.Counter[str] = collections.Counter()
    call = CatalogClient.call
    run_once = raw_object_workers.RawObjectWorkerPool._run_once_with_recovery
    read_one = raw_object_workers.RawObjectWorkerPool._read_with_recovery

    async def counted_call(self, method, params=None, **kwargs):
        counts[method] += 1
        return await call(self, method, params, **kwargs)

    async def counted_run_once(self, *args, **kwargs):
        counts["raw_worker_round_trip"] += 1
        return await run_once(self, *args, **kwargs)

    async def counted_read_one(self, *args, **kwargs):
        counts["raw_worker_round_trip"] += 1
        return await read_one(self, *args, **kwargs)

    monkeypatch.setattr(CatalogClient, "call", counted_call)
    monkeypatch.setattr(raw_object_workers.RawObjectWorkerPool, "_run_once_with_recovery", counted_run_once)
    monkeypatch.setattr(raw_object_workers.RawObjectWorkerPool, "_read_with_recovery", counted_read_one)

    with live_catalog_harness.provision_live_catalog() as live:
        owner_id = live.create_user("archive-bundle@example.test")
        token = live.create_device_token(owner_id=owner_id, device_id="cinder")
        session_id, generation_id = uuid4(), uuid4()
        base = datetime(2026, 11, 1, tzinfo=UTC)
        texts = []
        for index in range(300):
            pair = (f'{{"q":{index}}}', f'{{"a":{index}}}')
            texts.extend(pair)
            live.commit_session(
                owner_id=owner_id,
                session_id=session_id,
                generation_id=generation_id,
                texts=pair,
                now=base + timedelta(seconds=index),
            )
        counts.clear()
        with live.http_client() as client:
            response = client.get(f"/agents/sessions/{session_id}/archive-bundle", headers={"X-Agents-Token": token})

    assert response.status_code == 200, response.text
    raw = gzip.decompress(base64.b64decode(response.json()["archive"]["jsonl_b64_gzip"]))
    assert raw == "".join(f"{text}\n" for text in texts).encode()
    assert response.json()["archive"]["sha256"] == hashlib.sha256(raw).hexdigest()
    assert counts["storage.session.raw_manifest.v2"] == 2
    assert counts["raw_worker_round_trip"] <= 8
