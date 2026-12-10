from __future__ import annotations

import asyncio
import hashlib
from datetime import UTC
from datetime import datetime
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest

from zerg.services.search_v2_projector import PROJECTOR_IDLE_POLL_SECONDS
from zerg.services.search_v2_projector import PROJECTOR_LEASE_SECONDS
from zerg.services.search_v2_projector import SearchV2Projector
from zerg.services.search_v2_projector import _run_forever
from zerg.services.search_v2_projector import _run_worker
from zerg.storage_v2.render_objects import RenderObjectCorruptError


class FakeClient:
    def __init__(self, responses):
        self.responses = responses
        self.calls: list[tuple[str, dict]] = []

    async def call(self, method, params=None, **_kwargs):
        value = dict(params or {})
        self.calls.append((method, value))
        response = self.responses[method]
        return response(value) if callable(response) else response


class FakeRenderWorkers:
    def __init__(self, decoded):
        self.decoded = decoded
        self.calls: list[tuple[str, str, str]] = []

    async def read(self, object_path, object_hash, *, lane):
        self.calls.append((object_path, object_hash, lane))
        return self.decoded


@pytest.mark.asyncio
async def test_search_projector_workers_refill_independently():
    both_started = asyncio.Event()
    active = 0

    class Projector:
        async def run_once(self, *, limit):
            nonlocal active
            assert limit == 1
            active += 1
            if active == 2:
                both_started.set()
            await asyncio.wait_for(both_started.wait(), timeout=0.1)
            raise asyncio.CancelledError

    with pytest.raises(asyncio.CancelledError):
        await _run_forever(Projector(), worker_count=2)
    assert active == 2


@pytest.mark.asyncio
async def test_search_projector_backs_off_when_the_claim_ledger_is_empty(monkeypatch):
    class Projector:
        async def run_once(self, *, limit):
            assert limit == 1
            return 0

    async def stop_after_observation(delay):
        assert delay == PROJECTOR_IDLE_POLL_SECONDS
        raise asyncio.CancelledError

    monkeypatch.setattr("zerg.services.search_v2_projector.asyncio.sleep", stop_after_observation)
    with pytest.raises(asyncio.CancelledError):
        await _run_worker(Projector())


@pytest.mark.asyncio
async def test_search_projector_quarantines_corrupt_render_object(monkeypatch):
    session_id = str(uuid4())
    catalog = FakeClient({"projector.state.fail.v2": {"changed": True}})
    projector = SearchV2Projector(catalog=catalog, search=SimpleNamespace(), render_workers=SimpleNamespace())

    async def project(**_kwargs):
        raise RenderObjectCorruptError("unsupported render shape")

    monkeypatch.setattr(projector, "_project", project)
    await projector._run_claim(
        {"session_id": session_id, "claimed_revision": "1", "failure_count": 0},
        claim_token=str(uuid4()),
    )

    failed = next(params for method, params in catalog.calls if method == "projector.state.fail.v2")
    assert failed["error_code"] == "render_object_permanent"
    assert failed["retry_at"] == failed["failed_at"]


@pytest.mark.asyncio
async def test_search_projector_overlaps_claimed_sessions(monkeypatch):
    store_id = str(uuid4())
    catalog = FakeClient(
        {
            "projector.store.bind.v2": {"changed": True},
            "projector.state.claim.v2": {"claimed": [{"session_id": "one"}, {"session_id": "two"}]},
        }
    )
    search = FakeClient({"search.ping.v2": {"store_id": store_id, "schema_generation": "searchd-test"}})
    projector = SearchV2Projector(catalog=catalog, search=search, render_workers=SimpleNamespace())
    started: set[str] = set()
    both_started = asyncio.Event()

    async def run_claim(state, *, claim_token):
        assert claim_token
        started.add(state["session_id"])
        if len(started) == 2:
            both_started.set()
        await asyncio.wait_for(both_started.wait(), timeout=0.1)

    monkeypatch.setattr(projector, "_run_claim", run_claim)

    assert await projector.run_once(limit=2) == 2
    assert started == {"one", "two"}
    claim_call = next(params for method, params in catalog.calls if method == "projector.state.claim.v2")
    assert claim_call["lease_seconds"] == PROJECTOR_LEASE_SECONDS == 3_600


@pytest.mark.asyncio
async def test_search_projector_deletes_retired_session():
    session_id = str(uuid4())
    store_id = str(uuid4())
    catalog = FakeClient(
        {
            "projector.store.bind.v2": {},
            "projector.state.claim.v2": {"claimed": [{"session_id": session_id, "claimed_revision": "9", "failure_count": 0}]},
            "storage.session.render_objects.ids.v2": {"found": True, "deleted": False, "retired": True},
            "projector.state.complete.v2": {},
        }
    )
    search = FakeClient(
        {
            "search.ping.v2": {"store_id": store_id, "schema_generation": "test"},
            "search.session.delete.v2": {"deleted": True},
        }
    )
    projector = SearchV2Projector(catalog=catalog, search=search, render_workers=SimpleNamespace(), worker_id="test")

    assert await projector.run_once(now=datetime.now(UTC)) == 1
    assert any(method == "search.session.delete.v2" for method, _ in search.calls)
    assert any(method == "projector.state.complete.v2" for method, _ in catalog.calls)


@pytest.mark.asyncio
async def test_search_projector_indexes_frozen_manifest_then_completes_claim(monkeypatch):
    session_id = str(uuid4())
    generation_id = str(uuid4())
    source_epoch = uuid4()
    claim_token = str(uuid4())
    object_id = hashlib.sha256(b"render-object").hexdigest()
    search_store_id = str(uuid4())
    record = SimpleNamespace(
        event_id="event-1",
        order_time_us=1_720_780_400_000_000,
        source_position=12,
        event_subordinal=0,
        role="user",
        content_text="speed of light database",
        tool_name=None,
        tool_output_text=None,
        tool_call_id=None,
        thread_id="thread-subagent",
        branch_kind="subagent",
    )
    decoded = SimpleNamespace(
        object_hash=object_id,
        spec=SimpleNamespace(
            session_id=UUID(session_id),
            render_generation=UUID(generation_id),
            provider="codex",
            machine_id="cinder",
            opaque_source_id="history.jsonl",
            source_epoch=source_epoch,
            records=(record,),
        ),
    )
    now = datetime.now(UTC).replace(microsecond=0)
    catalog = FakeClient(
        {
            "projector.store.bind.v2": {"changed": True, "invalidated_states": 0},
            "projector.state.claim.v2": {
                "claimed": [
                    {
                        "session_id": session_id,
                        "claimed_revision": "7",
                        "failure_count": 0,
                    }
                ]
            },
            "storage.session.render_objects.ids.v2": {
                "found": True,
                "deleted": False,
                "snapshot_revision": "7",
                "generation_id": generation_id,
                "snapshot_object_count": 1,
                "snapshot_event_count": 1,
                "session": {
                    "owner_id": "42",
                    "project": "longhouse",
                    "provider": "codex",
                    "environment": "test",
                    "device_id": "canonical-cinder",
                    "cwd": "/workspace/longhouse",
                    "git_repo": "cipher982/longhouse",
                    "started_at": now.isoformat(),
                    "hidden_from_default_timeline": True,
                    "primary_thread_is_worker_only": True,
                },
                "object_ids": [object_id],
                "has_more": False,
            },
            "storage.session.render_objects.read.v2": {
                "found": True,
                "snapshot_revision": "7",
                "generation_id": generation_id,
                "objects": [
                    {
                        "object_id": object_id,
                        "object_hash": object_id,
                        "object_path": f"render/v2/{object_id}.zst",
                    }
                ],
            },
            "projector.state.complete.v2": {"changed": True},
            "projector.state.fail.v2": {"changed": True},
        }
    )
    search = FakeClient(
        {
            "search.ping.v2": {
                "ready": True,
                "schema_generation": "searchd-test-v1",
                "store_id": search_store_id,
            },
            # Nothing indexed yet, so every object needs the real decode path.
            "search.index.objects.reuse.v2": {"reused": {}, "missing": []},
            "search.index.objects.v2": {"results": [{"created": True}]},
            "search.index.publish.v2": {"published": True},
        }
    )
    workers = FakeRenderWorkers(decoded)
    projector = SearchV2Projector(catalog=catalog, search=search, render_workers=workers, worker_id="test-worker")

    # Pin the token so the assertion proves one claim identity is completed.
    import zerg.services.search_v2_projector as projector_module

    monkeypatch.setattr(projector_module, "uuid4", lambda: UUID(claim_token))
    assert await projector.run_once(now=now) == 1

    assert workers.calls == [(f"render/v2/{object_id}.zst", object_id, "background")]
    binding_call = next(params for method, params in catalog.calls if method == "projector.store.bind.v2")
    assert binding_call["store_id"] == search_store_id
    index_call = next(params["objects"][0] for method, params in search.calls if method == "search.index.objects.v2")
    assert index_call["desired_revision"] == "7"
    assert index_call["records"][0]["record_ordinal"] == 0
    assert index_call["records"][0]["branch_kind"] == "subagent"
    publish_call = next(params for method, params in search.calls if method == "search.index.publish.v2")
    assert publish_call["object_count"] == 1
    assert publish_call["event_count"] == 1
    assert publish_call["device_id"] == "canonical-cinder"
    assert publish_call["hidden_from_default_timeline"] is True
    assert publish_call["test_scope_visible"] is False
    complete_call = next(params for method, params in catalog.calls if method == "projector.state.complete.v2")
    assert complete_call["claim_token"] == claim_token
    assert complete_call["completed_revision"] == 7


@pytest.mark.asyncio
async def test_search_projector_reuses_already_indexed_objects_without_reading_them(monkeypatch):
    """A re-projection must not re-decode objects searchd already holds.

    Render objects are content-addressed, so an object already indexed under this
    generation is byte-identical. Re-deriving it costs a storage read plus raw
    interaction replay per object and produces exactly the same rows. Paying that
    for the whole session on every revision is why sessions with thousands of
    objects never finished inside their lease and were re-claimed forever.
    """

    now = datetime(2026, 8, 2, tzinfo=UTC)
    claim_token = "00000000-0000-4000-8000-0000000000aa"
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_id = "b" * 64

    catalog = FakeClient(
        {
            "projector.state.claim.v2": {
                "claimed": [
                    {
                        "projector": "search-v2",
                        "session_id": session_id,
                        "claimed_revision": "7",
                        "failure_count": 0,
                    }
                ]
            },
            "storage.session.render_objects.ids.v2": {
                "found": True,
                "snapshot_revision": "7",
                "generation_id": generation_id,
                "snapshot_object_count": 1,
                "snapshot_event_count": 3,
                "session": {
                    "owner_id": "42",
                    "provider": "claude",
                    "environment": "local",
                    "device_id": "canonical-cinder",
                    "started_at": "2026-08-01T00:00:00+00:00",
                    "project": "zerg",
                },
                "object_ids": [object_id],
                "has_more": False,
            },
            "projector.state.complete.v2": {"changed": True},
            "projector.state.fail.v2": {"changed": True},
            "projector.store.bind.v2": {"bound": True},
        }
    )
    search = FakeClient(
        {
            "search.ping.v2": {
                "ready": True,
                "schema_generation": "searchd-test-v1",
                "store_id": str(uuid4()),
            },
            # searchd already holds this object under the same generation.
            "search.index.objects.reuse.v2": {"reused": {object_id: 3}, "missing": []},
            "search.index.publish.v2": {"published": True},
        }
    )
    workers = FakeRenderWorkers({})
    projector = SearchV2Projector(catalog=catalog, search=search, render_workers=workers, worker_id="test-worker")

    import zerg.services.search_v2_projector as projector_module

    monkeypatch.setattr(projector_module, "uuid4", lambda: UUID(claim_token))
    assert await projector.run_once(now=now) == 1

    # The expensive half never ran: no storage read, no re-index.
    assert workers.calls == []
    assert not any(method == "search.index.objects.v2" for method, _ in search.calls)
    # The one batch covers the whole id range, so searchd can close the
    # membership of any object no longer listed.
    reuse_calls = [params for method, params in search.calls if method == "search.index.objects.reuse.v2"]
    assert [(call["object_ids"], call["after_object_id"], call["through_end"]) for call in reuse_calls] == [([object_id], None, True)]
    # ...and the publish still describes the complete object set, because reuse
    # records membership at the new revision.
    publish_call = next(params for method, params in search.calls if method == "search.index.publish.v2")
    assert publish_call["object_count"] == 1
    assert publish_call["event_count"] == 3
    assert publish_call["device_id"] == "canonical-cinder"
    complete_call = next(params for method, params in catalog.calls if method == "projector.state.complete.v2")
    assert complete_call["completed_revision"] == 7


def _one_record_projector(record: SimpleNamespace) -> tuple[SearchV2Projector, FakeClient, FakeClient, datetime]:
    """A projector over one session holding one render object with `record`."""
    session_id = str(uuid4())
    generation_id = str(uuid4())
    source_epoch = uuid4()
    envelope_id = "a" * 64
    object_id = hashlib.sha256(b"legacy-render-object").hexdigest()
    decoded = SimpleNamespace(
        object_hash=object_id,
        spec=SimpleNamespace(
            session_id=UUID(session_id),
            render_generation=UUID(generation_id),
            provider="claude",
            machine_id="cinder",
            opaque_source_id="history.jsonl",
            source_epoch=source_epoch,
            source_envelope_id=envelope_id,
            records=(record,),
        ),
    )
    now = datetime.now(UTC).replace(microsecond=0)
    catalog = FakeClient(
        {
            "projector.store.bind.v2": {"changed": True, "invalidated_states": 0},
            "projector.state.claim.v2": {"claimed": [{"session_id": session_id, "claimed_revision": "1", "failure_count": 0}]},
            "storage.session.render_objects.ids.v2": {
                "found": True,
                "snapshot_revision": "1",
                "generation_id": generation_id,
                "snapshot_object_count": 1,
                "snapshot_event_count": 1,
                "session": {
                    "owner_id": "42",
                    "project": "longhouse",
                    "provider": "claude",
                    "environment": "local",
                    "cwd": "/workspace/longhouse",
                    "git_repo": "cipher982/longhouse",
                    "started_at": now.isoformat(),
                },
                "object_ids": [object_id],
                "has_more": False,
            },
            "storage.session.render_objects.read.v2": {
                "found": True,
                "snapshot_revision": "1",
                "generation_id": generation_id,
                "objects": [{"object_id": object_id, "object_hash": object_id, "object_path": "render.zst"}],
            },
            "projector.state.complete.v2": {"changed": True},
            "projector.state.fail.v2": {"changed": True},
        }
    )
    search = FakeClient(
        {
            "search.ping.v2": {"ready": True, "schema_generation": "searchd-test-v1", "store_id": str(uuid4())},
            # Nothing indexed yet, so every object needs the real decode path.
            "search.index.objects.reuse.v2": {"reused": {}, "missing": []},
            "search.index.objects.v2": {"results": [{"created": True}]},
            "search.index.publish.v2": {"published": True},
        }
    )
    projector = SearchV2Projector(catalog=catalog, search=search, render_workers=FakeRenderWorkers(decoded))
    return projector, catalog, search, now


@pytest.mark.asyncio
async def test_search_projector_indexes_stored_kinds_and_never_opens_raw():
    record = SimpleNamespace(
        event_id="event-1",
        order_time_us=1,
        source_position=0,
        event_subordinal=0,
        raw_record_ordinal=0,
        role="user",
        content_text="<command-name>/effort</command-name>",
        interaction_kind="durable_user_message",
        tool_name=None,
        tool_output_text=None,
        tool_call_id=None,
        thread_id=None,
        branch_kind=None,
    )
    projector, catalog, search, now = _one_record_projector(record)

    assert await projector.run_once(now=now) == 1
    index_call = next(params["objects"][0] for method, params in search.calls if method == "search.index.objects.v2")
    # The object's stored kind is indexed as is, even though a raw replay would
    # call it local_control; only the write-time backfill corrects it.
    assert index_call["records"][0]["interaction_kind"] == "durable_user_message"
    assert not any(method.endswith("raw_manifest.v2") for method, _ in catalog.calls)


@pytest.mark.asyncio
async def test_search_projector_clips_a_huge_string_tool_input_to_what_searchd_accepts():
    """A Codex apply_patch input is one raw string; on david010 one was 97 KB.

    The projector sent it whole, searchd rejected the record ("search record
    tool_input_text is invalid", cap 64 KiB) and the session's projection failed
    on every retry. It is clipped by UTF-8 bytes, so multibyte text and a lone
    surrogate still fit.
    """
    from zerg.searchd.hydration import TOOL_INPUT_TEXT_MAX_BYTES
    from zerg.searchd.server import _index_object_params

    patch = (
        "*** Begin Patch\n*** Update File: web/src/pages/SwarmMapPage.tsx\n+ \ud800\n"
        + '+  const label = "caf\u00e9 \u2014 \U0001f680";\n' * 3_000
        + "*** End Patch\n"
    )
    assert len(patch.encode("utf-8", "replace")) > 65_536
    record = SimpleNamespace(
        event_id="event-1",
        order_time_us=1,
        source_position=0,
        event_subordinal=0,
        raw_record_ordinal=0,
        role="assistant",
        content_text=None,
        interaction_kind=None,
        tool_name="apply_patch",
        tool_input_json=patch,
        tool_output_text=None,
        tool_call_id="call-1",
        thread_id=None,
        branch_kind=None,
    )
    projector, catalog, search, now = _one_record_projector(record)

    assert await projector.run_once(now=now) == 1
    assert [method for method, _ in catalog.calls if method.startswith("projector.state.")][-1] == "projector.state.complete.v2"
    index_call = next(params["objects"][0] for method, params in search.calls if method == "search.index.objects.v2")
    text = index_call["records"][0]["tool_input_text"]
    assert text.startswith("*** Begin Patch\n*** Update File:")
    assert "+ ?\n" in text
    assert len(text.encode()) <= TOOL_INPUT_TEXT_MAX_BYTES
    # searchd's own wire validation accepts what the projector sends.
    assert _index_object_params(index_call)["records"][0]["tool_input_text"] == text


@pytest.mark.asyncio
async def test_search_projector_caches_store_binding_ping_within_ttl():
    from datetime import timedelta

    from zerg.services.search_v2_projector import STORE_BINDING_RECHECK_SECONDS

    store_id = str(uuid4())
    catalog = FakeClient(
        {
            "projector.store.bind.v2": {"changed": True},
            "projector.state.claim.v2": {"claimed": []},
        }
    )
    search = FakeClient({"search.ping.v2": {"store_id": store_id, "schema_generation": "searchd-test"}})
    projector = SearchV2Projector(catalog=catalog, search=search, render_workers=SimpleNamespace())
    t0 = datetime(2026, 12, 4, 3, 0, tzinfo=UTC)

    await projector.run_once(now=t0)
    await projector.run_once(now=t0 + timedelta(seconds=10))
    await projector.run_once(now=t0 + timedelta(seconds=30))
    assert sum(1 for method, _ in search.calls if method == "search.ping.v2") == 1

    await projector.run_once(now=t0 + timedelta(seconds=STORE_BINDING_RECHECK_SECONDS + 1))
    assert sum(1 for method, _ in search.calls if method == "search.ping.v2") == 2


@pytest.mark.asyncio
@pytest.mark.parametrize("snapshot_size", [0, 5])
async def test_search_projector_reuse_batches_cover_the_whole_id_range(monkeypatch, snapshot_size):
    """searchd closes the membership of unlisted objects only inside ranges the batches cover.

    Batches must tile the sorted id list across catalog pages with no gap, and
    the last one must run to the end, including for an empty snapshot.
    """

    import zerg.services.search_v2_projector as projector_module

    monkeypatch.setattr(projector_module, "REUSE_BATCH_SIZE", 2)
    session_id = str(uuid4())
    generation_id = str(uuid4())
    object_ids = [f"{index:x}" * 64 for index in range(1, snapshot_size + 1)]
    pages = [object_ids[:3], object_ids[3:]] if object_ids else [[]]

    def ids_page(params):
        after = params["after_object_id"]
        index = 0 if after is None else next(n for n, page in enumerate(pages) if page and page[-1] == after) + 1
        return {
            "found": True,
            "snapshot_revision": "7",
            "generation_id": generation_id,
            "snapshot_object_count": snapshot_size,
            "snapshot_event_count": snapshot_size,
            "session": {
                "owner_id": "42",
                "provider": "claude",
                "environment": "local",
                "started_at": "2026-08-01T00:00:00+00:00",
            },
            "object_ids": pages[index],
            "has_more": index < len(pages) - 1,
        }

    catalog = FakeClient(
        {
            "projector.state.claim.v2": {
                "claimed": [{"projector": "search-v2", "session_id": session_id, "claimed_revision": "7", "failure_count": 0}]
            },
            "storage.session.render_objects.ids.v2": ids_page,
            "projector.state.complete.v2": {"changed": True},
            "projector.state.fail.v2": {"changed": True},
            "projector.store.bind.v2": {"bound": True},
        }
    )
    search = FakeClient(
        {
            "search.ping.v2": {"ready": True, "schema_generation": "searchd-test-v1", "store_id": str(uuid4())},
            "search.index.objects.reuse.v2": lambda params: {
                "reused": {object_id: 1 for object_id in params["object_ids"]},
                "missing": [],
            },
            "search.index.publish.v2": {"published": True},
        }
    )
    projector = SearchV2Projector(catalog=catalog, search=search, render_workers=FakeRenderWorkers({}), worker_id="test-worker")

    assert await projector.run_once(now=datetime(2026, 8, 2, tzinfo=UTC)) == 1

    reuse_calls = [
        (params["object_ids"], params["after_object_id"], params["through_end"])
        for method, params in search.calls
        if method == "search.index.objects.reuse.v2"
    ]
    if snapshot_size == 0:
        assert reuse_calls == [([], None, True)]
    else:
        a, b, c, d, e = object_ids
        assert reuse_calls == [([a, b], None, False), ([c], b, False), ([d, e], c, True)]
    assert not any(method == "projector.state.fail.v2" for method, _ in catalog.calls)
