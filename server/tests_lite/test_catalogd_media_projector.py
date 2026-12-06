from __future__ import annotations

from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import MediaObject
from zerg.catalogd.models import SessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.catalogd.store import SEARCH_REPROJECT_SETTLE
from zerg.catalogd.store import _session_media_ref_dto
from zerg.embedding_space import EMBEDDING_PROJECTOR_ID


def test_session_media_refs_hide_legacy_unlinked_previews():
    base = {
        "media_hash": "a" * 64,
        "envelope_id": None,
        "ref_key": "inline:0",
        "media_state": "present",
        "mime_type": "image/jpeg",
        "byte_size": 123,
        "thumb_hash": "b" * 64,
        "thumb_state": "present",
        "thumb_derived_from": None,
        "width": 100,
        "height": 100,
    }
    assert _session_media_ref_dto(base)["thumb_hash"] is None
    base["thumb_derived_from"] = base["media_hash"]
    assert _session_media_ref_dto(base)["thumb_hash"] == "b" * 64


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-media-projector-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _media_params(
    *,
    media_hash: str,
    state: str,
    observed_at: datetime,
    session_id: str | None = None,
    thumb_hash: str | None = None,
    derived_from: str | None = None,
) -> dict:
    present = state == "present"
    params = {
        "media_hash": media_hash,
        "state": state,
        "mime_type": "image/png" if present else None,
        "byte_size": 123 if present else None,
        "object_path": f"media/{media_hash[:2]}/{media_hash}.bin" if present else None,
        "session_refs": ([{"session_id": session_id, "envelope_id": None, "ref_key": "inline:0"}] if session_id is not None else []),
        "observed_at": observed_at.isoformat(),
    }
    if thumb_hash is not None:
        params["thumb_hash"] = thumb_hash
    if derived_from is not None:
        params["derived_from"] = derived_from
    return params


@pytest.mark.asyncio
async def test_media_manifest_is_content_addressed_idempotent_and_restart_durable(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    media_hash = "a" * 64
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        engine = create_catalog_engine(database_path)
        with Session(engine) as db:
            db.add(
                StorageSession(
                    session_id=session_id,
                    tenant_id="default",
                    owner_id="1",
                    provider="codex",
                    environment="test",
                    machine_id="test",
                    started_at=now,
                    last_activity_at=now,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    commit_seq=0,
                    created_at=now,
                    updated_at=now,
                )
            )
            db.commit()
        engine.dispose()
        missing = _media_params(
            media_hash=media_hash,
            state="missing",
            observed_at=now,
            session_id=session_id,
        )
        first = await client.call("storage.media.commit.v2", missing)
        replay = await client.call("storage.media.commit.v2", missing)
        assert first["created"] is True and first["commit_seq"] == "1"
        assert first["media"]["state"] == "missing"
        assert replay["exact_replay"] is True and replay["commit_seq"] == "1"

        present = _media_params(
            media_hash=media_hash,
            state="present",
            observed_at=now + timedelta(seconds=1),
            session_id=session_id,
        )
        completed = await client.call("storage.media.commit.v2", present)
        assert completed["commit_seq"] == "2"
        assert completed["media"]["state"] == "present"
        assert len(completed["refs"]) == 1

        mime_alias = {**present, "mime_type": "application/octet-stream"}
        alias_replay = await client.call("storage.media.commit.v2", mime_alias)
        assert alias_replay["exact_replay"] is True
        assert alias_replay["media"]["mime_type"] == "image/png"

        moved_path = {**present, "object_path": f"compacted/{media_hash}.bin"}
        moved_replay = await client.call("storage.media.commit.v2", moved_path)
        assert moved_replay["exact_replay"] is True
        assert moved_replay["media"]["object_path"] == present["object_path"]

        conflicting_size = {**present, "byte_size": 124}
        with pytest.raises(CatalogRemoteError) as conflict:
            await client.call("storage.media.commit.v2", conflicting_size)
        assert conflict.value.code == "conflict"

        corrupt_hash = "b" * 64
        deleted_hash = "c" * 64
        await client.call(
            "storage.media.commit.v2",
            _media_params(media_hash=corrupt_hash, state="corrupt", observed_at=now),
        )
        await client.call(
            "storage.media.commit.v2",
            _media_params(media_hash=deleted_hash, state="deleted", observed_at=now),
        )
        existence = await client.call(
            "storage.media.exists.batch.v2",
            {"media_hashes": [media_hash, corrupt_hash, deleted_hash, "d" * 64], "owner_id": "1"},
        )
        assert [row["state"] for row in existence["objects"]] == [
            "present",
            "missing",
            "missing",
            "missing",
        ]
        other_owner = await client.call(
            "storage.media.exists.batch.v2",
            {"media_hashes": [media_hash], "owner_id": "2"},
        )
        assert other_owner["objects"][0]["state"] == "missing"
        hidden = await client.call(
            "storage.media.read.v2",
            {"media_hash": media_hash, "session_id": None, "owner_id": "2", "limit": 10},
        )
        assert hidden["found"] is False
        with pytest.raises(CatalogRemoteError) as resurrection:
            await client.call(
                "storage.media.commit.v2",
                _media_params(media_hash=deleted_hash, state="present", observed_at=now),
            )
        assert resurrection.value.code == "conflict"
    finally:
        await client.close()
        await daemon.close()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        read = await client.call(
            "storage.media.read.v2",
            {"media_hash": media_hash, "session_id": session_id, "owner_id": "1", "limit": 100},
        )
        assert read["found"] is True
        assert read["media"]["state"] == "present"
        assert read["refs"][0]["session_id"] == session_id
        assert (await client.call("ping.v2"))["commit_seq"] == "4"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_media_reference_cannot_resurrect_tombstoned_session(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            SessionTombstone.__table__.insert().values(
                session_id=session_id,
                deletion_revision=17,
                deleted_at=now,
                commit_seq=1,
            )
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as deleted:
            await client.call(
                "storage.media.commit.v2",
                _media_params(media_hash="e" * 64, state="missing", observed_at=now, session_id=session_id),
            )
        assert deleted.value.code == "session_deleted"
        assert deleted.value.details["deletion_revision"] == "17"
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.connect() as connection:
        assert connection.execute(MediaObject.__table__.select()).first() is None
    engine.dispose()


@pytest.mark.asyncio
async def test_projector_state_coalesces_claims_completion_failure_and_restart(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    projector = "render-v2"
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        advance = {
            "projector": projector,
            "session_id": session_id,
            "desired_revision": 1,
            "observed_at": now.isoformat(),
        }
        first = await client.call("projector.state.advance.v2", advance)
        replay = await client.call("projector.state.advance.v2", advance)
        assert first["changed"] is True and first["commit_seq"] == "1"
        assert replay["changed"] is False and replay["commit_seq"] == "1"
        await client.call("projector.state.advance.v2", {**advance, "desired_revision": 2})

        claim_token = str(uuid4())
        claim = {
            "projector": projector,
            "worker_id": "worker-a",
            "claim_token": claim_token,
            "now": now.isoformat(),
            "lease_seconds": 60,
            "limit": 10,
        }
        claimed = await client.call("projector.state.claim.v2", claim)
        claimed_replay = await client.call("projector.state.claim.v2", claim)
        assert claimed["claimed"][0]["claimed_revision"] == "2"
        assert claimed_replay["exact_replay"] is True

        await client.call("projector.state.advance.v2", {**advance, "desired_revision": 5})
        completed = await client.call(
            "projector.state.complete.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "claim_token": claim_token,
                "completed_revision": 2,
                "completed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        assert completed["state"]["desired_revision"] == "5"
        assert completed["state"]["completed_revision"] == "2"
        lag = await client.call(
            "projector.state.list_lag.v2",
            {"projector": projector, "after_session_id": None, "limit": 100},
        )
        assert [(row["desired_revision"], row["completed_revision"]) for row in lag["states"]] == [("5", "2")]
        assert lag["lag_count"] == 1
        assert lag["indexed_through"] == "4"

        failure_token = str(uuid4())
        second_claim = await client.call("projector.state.claim.v2", {**claim, "claim_token": failure_token})
        assert second_claim["claimed"][0]["claimed_revision"] == "5"
        retry_at = now + timedelta(minutes=1)
        failure = {
            "projector": projector,
            "session_id": session_id,
            "claim_token": failure_token,
            "error_code": "parser_failed",
            "error_message": "bad input",
            "failed_at": (now + timedelta(seconds=2)).isoformat(),
            "retry_at": retry_at.isoformat(),
        }
        failed = await client.call("projector.state.fail.v2", failure)
        failed_replay = await client.call("projector.state.fail.v2", failure)
        assert failed["state"]["failure_count"] == 1
        assert failed_replay["exact_replay"] is True
        too_early = await client.call(
            "projector.state.claim.v2",
            {**claim, "claim_token": str(uuid4()), "now": (now + timedelta(seconds=30)).isoformat()},
        )
        assert too_early["claimed"] == []

        final_token = str(uuid4())
        final_claim = await client.call(
            "projector.state.claim.v2",
            {**claim, "claim_token": final_token, "now": retry_at.isoformat()},
        )
        assert final_claim["claimed"][0]["claimed_revision"] == "5"
        final = {
            "projector": projector,
            "session_id": session_id,
            "claim_token": final_token,
            "completed_revision": 5,
            "completed_at": (retry_at + timedelta(seconds=1)).isoformat(),
        }
        done = await client.call("projector.state.complete.v2", final)
        done_replay = await client.call("projector.state.complete.v2", final)
        assert done["state"]["completed_revision"] == "5"
        assert done_replay["exact_replay"] is True
        terminal_claim_replay = await client.call(
            "projector.state.claim.v2",
            {**claim, "claim_token": final_token, "now": retry_at.isoformat()},
        )
        assert terminal_claim_replay["exact_replay"] is True
        assert terminal_claim_replay["claimed"] == []
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_catalog_restart_releases_projector_claim_without_losing_completed_revision(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    projector = "search-v2"
    old_runtime_boot_id = str(uuid4())
    old_worker_id = f"search-v2:{old_runtime_boot_id}"
    daemon = CatalogDaemon(
        database_path=database_path,
        socket_path=socket_path,
        runtime_boot_id=old_runtime_boot_id,
    )
    await daemon.start()
    client = CatalogClient(socket_path)
    first_token = str(uuid4())
    try:
        await client.call(
            "projector.state.advance.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "desired_revision": 5,
                "observed_at": now.isoformat(),
            },
        )
        await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": old_worker_id,
                "claim_token": first_token,
                "now": now.isoformat(),
                "lease_seconds": 3_600,
                "limit": 1,
            },
        )
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "claim_token": first_token,
                "completed_revision": 5,
                "completed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        await client.call(
            "projector.state.advance.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "desired_revision": 9,
                "observed_at": (now + timedelta(seconds=2)).isoformat(),
            },
        )
        second_token = str(uuid4())
        claimed = await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": old_worker_id,
                "claim_token": second_token,
                # search-v2 settles after a completed pass before it can be reclaimed.
                "now": (now + timedelta(seconds=2) + SEARCH_REPROJECT_SETTLE).isoformat(),
                "lease_seconds": 3_600,
                "limit": 1,
            },
        )
        assert claimed["claimed"][0]["completed_revision"] == "5"
    finally:
        await client.close()
        await daemon.close()

    new_runtime_boot_id = str(uuid4())
    restarted = CatalogDaemon(
        database_path=database_path,
        socket_path=socket_path,
        runtime_boot_id=new_runtime_boot_id,
    )
    await restarted.start()
    restarted_client = CatalogClient(socket_path)
    try:
        reclaimed = await restarted_client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": f"search-v2:{new_runtime_boot_id}",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=3)).isoformat(),
                "lease_seconds": 3_600,
                "limit": 1,
            },
        )
        assert reclaimed["claimed"][0]["session_id"] == session_id
        assert reclaimed["claimed"][0]["completed_revision"] == "5"
        assert reclaimed["claimed"][0]["claimed_revision"] == "9"
    finally:
        await restarted_client.close()
        await restarted.close()


@pytest.mark.asyncio
async def test_catalog_child_restart_preserves_claim_from_same_runtime_boot(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    runtime_boot_id = str(uuid4())
    worker_id = f"search-v2:{runtime_boot_id}"
    claim_token = str(uuid4())
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path, runtime_boot_id=runtime_boot_id)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call(
            "projector.state.advance.v2",
            {
                "projector": "search-v2",
                "session_id": session_id,
                "desired_revision": 9,
                "observed_at": now.isoformat(),
            },
        )
        await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": worker_id,
                "claim_token": claim_token,
                "now": now.isoformat(),
                "lease_seconds": 3_600,
                "limit": 1,
            },
        )
    finally:
        await client.close()
        await daemon.close()

    restarted = CatalogDaemon(database_path=database_path, socket_path=socket_path, runtime_boot_id=runtime_boot_id)
    await restarted.start()
    restarted_client = CatalogClient(socket_path)
    try:
        replay = await restarted_client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": worker_id,
                "claim_token": claim_token,
                "now": (now + timedelta(seconds=1)).isoformat(),
                "lease_seconds": 3_600,
                "limit": 1,
            },
        )
        assert replay["exact_replay"] is True
        assert replay["claimed"][0]["session_id"] == session_id
    finally:
        await restarted_client.close()
        await restarted.close()


@pytest.mark.asyncio
async def test_projectors_claim_oldest_update_first(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        session_ids = [str(uuid4()) for _ in range(4)]
        for projector, rows in (
            ("search-v2", ((session_ids[0], 10), (session_ids[1], 20))),
            ("render-v2", ((session_ids[2], 10), (session_ids[3], 20))),
        ):
            for offset, (session_id, desired_revision) in enumerate(rows):
                await client.call(
                    "projector.state.advance.v2",
                    {
                        "projector": projector,
                        "session_id": session_id,
                        "desired_revision": desired_revision,
                        "observed_at": (now + timedelta(seconds=offset)).isoformat(),
                    },
                )

        search_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "search-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=2)).isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )
        render_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "render-v2",
                "worker_id": "render-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=2)).isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )

        assert search_claim["claimed"][0]["session_id"] == session_ids[0]
        assert search_claim["claimed"][0]["claimed_revision"] == "10"
        assert render_claim["claimed"][0]["session_id"] == session_ids[2]
        assert render_claim["claimed"][0]["claimed_revision"] == "10"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_embedding_projector_claims_only_search_published_sessions(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    inactive_session = str(uuid4())
    published_session = str(uuid4())
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for offset, session_id in enumerate((inactive_session, published_session)):
            observed_at = (now + timedelta(seconds=offset)).isoformat()
            for projector in (EMBEDDING_PROJECTOR_ID, "render-v2"):
                await client.call(
                    "projector.state.advance.v2",
                    {
                        "projector": projector,
                        "session_id": session_id,
                        "desired_revision": 1,
                        "observed_at": observed_at,
                    },
                )

        await client.call(
            "projector.state.advance.v2",
            {
                "projector": "search-v2",
                "session_id": published_session,
                "desired_revision": 2,
                "observed_at": (now + timedelta(seconds=1)).isoformat(),
            },
        )
        search_token = str(uuid4())
        await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": "search-worker",
                "claim_token": search_token,
                "now": (now + timedelta(seconds=2)).isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": "search-v2",
                "session_id": published_session,
                "claim_token": search_token,
                "completed_revision": 2,
                "completed_at": (now + timedelta(seconds=3)).isoformat(),
            },
        )

        embedding_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": EMBEDDING_PROJECTOR_ID,
                "worker_id": "embedding-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=4)).isoformat(),
                "lease_seconds": 60,
                "limit": 2,
            },
        )
        render_claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": "render-v2",
                "worker_id": "render-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(seconds=4)).isoformat(),
                "lease_seconds": 60,
                "limit": 1,
            },
        )

        assert [row["session_id"] for row in embedding_claim["claimed"]] == [published_session]
        assert render_claim["claimed"][0]["session_id"] == inactive_session
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_projector_store_replacement_requeues_completed_state_exactly_once(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    projector = "search-v2"
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call(
            "projector.state.advance.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "desired_revision": 7,
                "observed_at": now.isoformat(),
            },
        )
        claim_token = str(uuid4())
        claim = {
            "projector": projector,
            "worker_id": "search-worker",
            "claim_token": claim_token,
            "now": now.isoformat(),
            "lease_seconds": 60,
            "limit": 10,
        }
        await client.call("projector.state.claim.v2", claim)
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "claim_token": claim_token,
                "completed_revision": 7,
                "completed_at": now.isoformat(),
            },
        )
        store_a = str(uuid4())
        binding = {
            "projector": projector,
            "store_id": store_a,
            "schema_generation": "searchd-test-v1",
            "observed_at": now.isoformat(),
        }
        first_bind = await client.call("projector.store.bind.v2", binding)
        assert first_bind["changed"] is True
        assert first_bind["invalidated_states"] == 1
        lag = await client.call(
            "projector.state.list_lag.v2",
            {"projector": projector, "after_session_id": None, "limit": 10},
        )
        assert lag["states"][0]["completed_revision"] == "0"

        reproject_token = str(uuid4())
        claimed = await client.call("projector.state.claim.v2", {**claim, "claim_token": reproject_token})
        assert claimed["claimed"][0]["claimed_revision"] == "7"
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "claim_token": reproject_token,
                "completed_revision": 7,
                "completed_at": now.isoformat(),
            },
        )
        replay = await client.call("projector.store.bind.v2", binding)
        assert replay["changed"] is False
        current = await client.call(
            "projector.state.list_lag.v2",
            {"projector": projector, "after_session_id": None, "limit": 10},
        )
        assert current["states"] == []

        replacement = await client.call(
            "projector.store.bind.v2",
            {**binding, "store_id": str(uuid4())},
        )
        assert replacement["changed"] is True
        assert replacement["invalidated_states"] == 1
        lagged_again = await client.call(
            "projector.state.list_lag.v2",
            {"projector": projector, "after_session_id": None, "limit": 10},
        )
        assert lagged_again["states"][0]["completed_revision"] == "0"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_projector_state_requeue_resets_only_explicit_completed_sessions(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    projector = "search-v2"
    session_ids = [str(uuid4()), str(uuid4())]
    target_session_id = min(session_ids)
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for session_id in session_ids:
            await client.call(
                "projector.state.advance.v2",
                {
                    "projector": projector,
                    "session_id": session_id,
                    "desired_revision": 7,
                    "observed_at": now.isoformat(),
                },
            )
        claim_token = str(uuid4())
        claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": "search-worker",
                "claim_token": claim_token,
                "now": now.isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert {state["session_id"] for state in claim["claimed"]} == set(session_ids)
        for session_id in session_ids:
            await client.call(
                "projector.state.complete.v2",
                {
                    "projector": projector,
                    "session_id": session_id,
                    "claim_token": claim_token,
                    "completed_revision": 7,
                    "completed_at": now.isoformat(),
                },
            )

        repaired = await client.call(
            "projector.state.requeue.v2",
            {
                "projector": projector,
                "session_ids": [target_session_id],
                "observed_at": now.isoformat(),
            },
        )
        assert repaired["changed"] is True
        assert repaired["requeued_session_ids"] == [target_session_id]
        assert repaired["missing_session_ids"] == []
        lag = await client.call(
            "projector.state.list_lag.v2",
            {"projector": projector, "after_session_id": None, "limit": 10},
        )
        assert [(state["session_id"], state["completed_revision"]) for state in lag["states"]] == [(target_session_id, "0")]

        replay = await client.call(
            "projector.state.requeue.v2",
            {
                "projector": projector,
                "session_ids": [target_session_id],
                "observed_at": now.isoformat(),
            },
        )
        assert replay["changed"] is False
        assert replay["requeued_session_ids"] == []
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_permanent_projector_failure_backs_off_instead_of_quarantining(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    projector = "search-v2"
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        advance = {
            "projector": projector,
            "session_id": session_id,
            "desired_revision": 1,
            "observed_at": now.isoformat(),
        }
        await client.call("projector.state.advance.v2", advance)
        claim_token = str(uuid4())
        claimed = await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": "search-worker",
                "claim_token": claim_token,
                "now": now.isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert claimed["claimed"][0]["claimed_revision"] == "1"
        failed = await client.call(
            "projector.state.fail.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "claim_token": claim_token,
                "error_code": "semantic_recovery_permanent",
                "error_message": "snapshot is too large",
                "failed_at": now.isoformat(),
                "retry_at": (now + timedelta(days=1)).isoformat(),
            },
        )
        # A "permanent" error is a statement about this build's parser, not
        # about the row. It takes a long backoff; it is never terminal. The old
        # contract wrote status="quarantined" with retry_at=None, which only
        # reopened if a NEW revision arrived -- so a session that had stopped
        # receiving writes stayed stuck forever and showed up in no counter.
        assert failed["state"]["status"] == "failed"
        assert failed["state"]["retry_at"] is not None
        assert failed["state"]["last_error_code"] == "semantic_recovery_permanent"

        blocked = await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": "search-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(minutes=1)).isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert blocked["claimed"] == []

        # No new revision, no operator RPC: the backoff alone reopens it, so a
        # deploy that fixes the parser heals the row on its own.
        healed = await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": "search-worker",
                "claim_token": str(uuid4()),
                "now": (now + timedelta(days=30)).isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert [row["session_id"] for row in healed["claimed"]] == [session_id]
        await client.call(
            "projector.state.fail.v2",
            {
                "projector": projector,
                "session_id": session_id,
                "claim_token": healed["claimed"][0]["claim_token"],
                "error_code": "semantic_recovery_permanent",
                "error_message": "snapshot is too large",
                "failed_at": (now + timedelta(days=30)).isoformat(),
                "retry_at": (now + timedelta(days=31)).isoformat(),
            },
        )

        unchanged = await client.call("projector.state.advance.v2", advance)
        assert unchanged["changed"] is False
        await client.call(
            "projector.state.advance.v2",
            {**advance, "desired_revision": 2},
        )
        reopened = await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": "search-worker",
                "claim_token": str(uuid4()),
                "now": now.isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert reopened["claimed"][0]["claimed_revision"] == "2"
        assert reopened["claimed"][0]["status"] == "claimed"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_projector_state_cannot_resurrect_or_claim_tombstoned_session(daemon_paths):
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    live_session_id = str(uuid4())
    deleted_session_id = str(uuid4())
    projector = "render-v2"
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        base = {
            "projector": projector,
            "desired_revision": 1,
            "observed_at": now.isoformat(),
        }
        await client.call("projector.state.advance.v2", {**base, "session_id": live_session_id})
    finally:
        await client.close()
        await daemon.close()

    engine = create_catalog_engine(database_path)
    with engine.begin() as connection:
        connection.execute(
            SessionTombstone.__table__.insert(),
            [
                {
                    "session_id": live_session_id,
                    "deletion_revision": 20,
                    "deleted_at": now,
                    "commit_seq": 2,
                },
                {
                    "session_id": deleted_session_id,
                    "deletion_revision": 21,
                    "deleted_at": now,
                    "commit_seq": 3,
                },
            ],
        )
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as deleted:
            await client.call(
                "projector.state.advance.v2",
                {**base, "session_id": deleted_session_id},
            )
        assert deleted.value.code == "session_deleted"
        assert deleted.value.details["deletion_revision"] == "21"

        claim = await client.call(
            "projector.state.claim.v2",
            {
                "projector": projector,
                "worker_id": "worker-a",
                "claim_token": str(uuid4()),
                "now": now.isoformat(),
                "lease_seconds": 60,
                "limit": 10,
            },
        )
        assert claim["claimed"] == []
        lag = await client.call(
            "projector.state.list_lag.v2",
            {"projector": projector, "after_session_id": None, "limit": 100},
        )
        assert lag["states"] == []
        assert lag["lag_count"] == 0
        assert lag["indexed_through"] == lag["commit_seq"]
    finally:
        await client.close()
        await daemon.close()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        lag = await client.call(
            "projector.state.list_lag.v2",
            {"projector": projector, "after_session_id": None, "limit": 100},
        )
        assert lag["states"] == []
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_media_manifest_records_the_derived_preview_and_survives_a_replay(daemon_paths):
    """The preview link is part of the manifest, and a later commit keeps it."""
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    media_hash = "c" * 64
    thumb_hash = "d" * 64
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        engine = create_catalog_engine(database_path)
        with Session(engine) as db:
            db.add(
                StorageSession(
                    session_id=session_id,
                    tenant_id="default",
                    owner_id="1",
                    provider="codex",
                    environment="test",
                    machine_id="test",
                    started_at=now,
                    last_activity_at=now,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    commit_seq=0,
                    created_at=now,
                    updated_at=now,
                )
            )
            db.commit()
        engine.dispose()

        with_preview = await client.call(
            "storage.media.commit.v2",
            _media_params(
                media_hash=media_hash,
                state="present",
                observed_at=now,
                session_id=session_id,
                thumb_hash=thumb_hash,
            ),
        )
        assert with_preview["media"]["thumb_hash"] == thumb_hash

        # A retry without the optional field must not erase the link.
        without = await client.call(
            "storage.media.commit.v2",
            _media_params(media_hash=media_hash, state="present", observed_at=now, session_id=session_id),
        )
        assert without["media"]["thumb_hash"] == thumb_hash

        read = await client.call(
            "storage.media.read.v2",
            {"media_hash": media_hash, "session_id": None, "owner_id": "1", "limit": 1},
        )
        assert read["media"]["thumb_hash"] == thumb_hash
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_naming_someone_elses_preview_grants_nothing(daemon_paths):
    """A content hash is an identifier, not authority.

    The attack: take a hash you happen to know, name it as your own image's
    preview, and read it. The preview only answers to the parent it was derived
    from, so a parent that merely names it does not reach it.
    """
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    victim_parent = "e" * 64
    victim_preview = "f" * 64
    attacker_parent = "a" * 64
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        engine = create_catalog_engine(database_path)
        with Session(engine) as db:
            db.add(
                StorageSession(
                    session_id=session_id,
                    tenant_id="default",
                    owner_id="1",
                    provider="codex",
                    environment="test",
                    machine_id="test",
                    started_at=now,
                    last_activity_at=now,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    commit_seq=0,
                    created_at=now,
                    updated_at=now,
                )
            )
            db.commit()
        engine.dispose()

        async def commit(media_hash, **overrides):
            params = _media_params(
                media_hash=media_hash,
                state="present",
                observed_at=now,
                session_id=overrides.pop("session_id", None),
            )
            params.update(overrides)
            return await client.call("storage.media.commit.v2", params)

        async def read(media_hash):
            return await client.call(
                "storage.media.read.v2",
                {"media_hash": media_hash, "session_id": None, "owner_id": "1", "limit": 1},
            )

        # The victim's image names its preview, and that preview names it back.
        await commit(victim_parent, session_id=session_id, thumb_hash=victim_preview)
        await commit(victim_preview, derived_from=victim_parent)
        assert (await read(victim_preview))["found"] is True, "the honest parent reaches its own preview"

        # The attacker's image names the same preview, but the preview was not
        # derived from the attacker's image, so the read stays refused.
        await commit(attacker_parent, session_id=session_id, thumb_hash=victim_preview)
        assert (await read(victim_preview))["found"] is True, "the honest parent still reaches it"
        stranger = "3" * 64
        await commit(stranger, derived_from=attacker_parent)
        assert (await read(stranger))["found"] is False, "a preview is not reachable through a parent it never came from"
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_a_preview_a_live_image_still_names_cannot_be_retired(daemon_paths):
    """A preview carries no session reference, so nothing else would stop a
    reaper from deleting bytes a live image still advertises."""
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    parent_hash = "5" * 64
    preview_hash = "6" * 64
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        engine = create_catalog_engine(database_path)
        with Session(engine) as db:
            db.add(
                StorageSession(
                    session_id=session_id,
                    tenant_id="default",
                    owner_id="1",
                    provider="codex",
                    environment="test",
                    machine_id="test",
                    started_at=now,
                    last_activity_at=now,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    commit_seq=0,
                    created_at=now,
                    updated_at=now,
                )
            )
            db.commit()
        engine.dispose()

        await client.call(
            "storage.media.commit.v2",
            _media_params(media_hash=parent_hash, state="present", observed_at=now, session_id=session_id, thumb_hash=preview_hash),
        )
        await client.call(
            "storage.media.commit.v2",
            _media_params(media_hash=preview_hash, state="present", observed_at=now, derived_from=parent_hash),
        )

        # The preview has no session reference of its own, so without this
        # guard a reaper would delete bytes a live image still advertises.
        with pytest.raises(CatalogRemoteError):
            await client.call(
                "storage.media.commit.v2",
                _media_params(media_hash=preview_hash, state="deleted", observed_at=now),
            )
    finally:
        await client.close()
        await daemon.close()


@pytest.mark.asyncio
async def test_search_projection_settles_before_reclaiming_a_session(daemon_paths):
    """A completed search-v2 pass rebuilds the whole session, so new revisions
    coalesce for SEARCH_REPROJECT_SETTLE instead of reclaiming at once."""
    database_path, socket_path = daemon_paths
    now = datetime.now(UTC).replace(microsecond=0)
    session_id = str(uuid4())
    worker_id = f"search-v2:{uuid4()}"
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path, runtime_boot_id=str(uuid4()))
    await daemon.start()
    client = CatalogClient(socket_path)

    async def advance(revision: int, at: datetime) -> None:
        await client.call(
            "projector.state.advance.v2",
            {"projector": "search-v2", "session_id": session_id, "desired_revision": revision, "observed_at": at.isoformat()},
        )

    async def claim(at: datetime) -> dict:
        return await client.call(
            "projector.state.claim.v2",
            {
                "projector": "search-v2",
                "worker_id": worker_id,
                "claim_token": str(uuid4()),
                "now": at.isoformat(),
                "lease_seconds": 3_600,
                "limit": 1,
            },
        )

    try:
        await advance(5, now)
        first = await claim(now)
        assert [row["session_id"] for row in first["claimed"]] == [session_id]
        completed_at = now + timedelta(seconds=1)
        await client.call(
            "projector.state.complete.v2",
            {
                "projector": "search-v2",
                "session_id": session_id,
                "claim_token": first["claimed"][0]["claim_token"],
                "completed_revision": 5,
                "completed_at": completed_at.isoformat(),
            },
        )
        await advance(6, completed_at + timedelta(seconds=1))
        await advance(9, completed_at + timedelta(seconds=2))

        assert (await claim(completed_at + SEARCH_REPROJECT_SETTLE - timedelta(seconds=1)))["claimed"] == []

        settled = await claim(completed_at + SEARCH_REPROJECT_SETTLE)
        assert [row["session_id"] for row in settled["claimed"]] == [session_id]
        assert settled["claimed"][0]["claimed_revision"] == "9"
    finally:
        await client.close()
        await daemon.close()
