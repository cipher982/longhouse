"""Every writer in contract 3 enqueues its session on the materializer, from the earliest place it can affect.

Control-plane spec transcript-replica.md, contract 3. The queue is faked with a
recorder; each test drives one writer and checks what it enqueued.
"""

from __future__ import annotations

import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.server import CatalogDaemon
from zerg.services import transcript_materializer
from zerg.services.transcript_materializer import CURRENT_TURN
from zerg.services.transcript_materializer import ingest_from_place
from zerg.services.transcript_materializer import place_at
from zerg.services.transcript_materializer import place_of_key


class RecordingQueue:
    def __init__(self) -> None:
        self.calls: list[tuple[str, str | None]] = []

    def enqueue(self, session_id, from_place=None) -> None:
        self.calls.append((str(session_id), from_place))


@pytest.fixture
def queue(monkeypatch):
    recorder = RecordingQueue()
    monkeypatch.setattr(transcript_materializer, "_queue", recorder)
    return recorder


KEY = [1_765_400_000_000_000, "cinder", "codex", "rollout.jsonl", "018f0c3a-7b2d-7f10-8a11-000000000001", 7, 0]


def test_an_ingest_commit_starts_at_its_first_row_or_earliest_fact():
    manifest = {"first_order_key": json.dumps(KEY)}
    appended = {"render_append": {"facts": []}}
    assert ingest_from_place(appended, manifest, []) == place_of_key(KEY)
    early = datetime.fromtimestamp((KEY[0] - 5_000_000) / 1_000_000, tz=UTC)
    assert ingest_from_place(appended, manifest, [{"kind": "turn.duration", "at": early.isoformat()}]) == place_at(early)
    for reason in ("new_transcript", "new_generation", "source_replaced"):
        assert ingest_from_place({"render_append": reason}, manifest, []) is None
    assert ingest_from_place({"render_append": "no_render"}, None, []) == CURRENT_TURN


@pytest.mark.asyncio
async def test_the_storage_ingest_commit_enqueues_its_session(monkeypatch, queue):
    from tests_lite.test_agents_storage_v2 import _InlineRenderPool
    from tests_lite.test_agents_storage_v2 import _payload
    from tests_lite.test_agents_storage_v2 import _storage_v2_stack
    from zerg.config import get_settings

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-mt-hook-") as stack:
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        committed = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert committed.status_code == 200, committed.text
        # The session's first commit: the whole session.
        assert queue.calls == [(payload["session_id"], None)]
        # An exact replay changes nothing and enqueues nothing.
        replay = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert replay.status_code == 200 and queue.calls == [(payload["session_id"], None)]


def test_an_arriving_image_enqueues_every_session_naming_it(queue):
    import zerg.routers.agents_storage_v2 as storage_router

    sessions = [str(uuid4()), str(uuid4())]
    storage_router._announce_media_arrival(sessions)
    assert queue.calls == [(sessions[0], CURRENT_TURN), (sessions[1], CURRENT_TURN)]


@pytest.mark.asyncio
async def test_a_host_rebuild_enqueues_the_whole_session(monkeypatch, tmp_path, queue):
    from tests_lite.test_agents_storage_v2 import _payload
    from tests_lite.test_agents_storage_v2 import _storage_v2_stack
    from tests_lite.test_render_shadow import _commit
    from tests_lite.test_render_shadow import _fake_normalizer
    from tests_lite.test_render_shadow import _ShadowRenderPool
    from zerg.config import get_settings
    from zerg.services import host_render as host_render_module
    from zerg.services.host_render import host_rebuild_session
    from zerg.services.render_shadow import NormalizerWorker

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "0")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-mt-host-") as stack:
        session_id, _payload_sent = await _commit(stack, witnessed=True, laptop_render=False)
        queue.calls.clear()
        monkeypatch.setattr(host_render_module, "_wake_clients", lambda sid, *, provider: None)
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps({"generation_id": str(uuid4()), "parser_revision": "engine-parser-v2", "ordering_revision": "semantic-order-v2"}),
        )
        records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"]["records"]
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=records))
        try:
            result = await host_rebuild_session(
                catalog=stack.catalog,
                raw_workers=stack.raw_workers,
                render_workers=stack.render_workers,
                worker=worker,
                session_id=session_id,
            )
        finally:
            await worker.close()
        assert result["written"] == 1 and result["current"]
        assert queue.calls == [(session_id, None)]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("changed", "expected"),
    [
        ({"resealed": 2, "rows_changed": 1, "resealed_from": "0abc"}, "0abc"),
        ({"resealed": 0, "rows_changed": 1}, CURRENT_TURN),
        ({"resealed": 0, "rows_changed": 0}, None),
    ],
)
async def test_a_semantic_repair_that_rewrote_rows_enqueues_from_the_earliest_reseal(monkeypatch, queue, changed, expected):
    import zerg.services.semantic_v2_projector as semantic_projector
    import zerg.services.session_pubsub as session_pubsub

    session_id = str(uuid4())

    class Catalog:
        async def call(self, method, params=None, **_kwargs):
            if method == "storage.session.projector.read.v2":
                session = {"provider": "claude", "owner_id": "42", "semantic_projection_version": 0}
                return {"found": True, "session": {**session, "current_render_generation": str(uuid4()), "render_state": "ready"}}
            raise AssertionError(method)

    async def repair(**kwargs):
        kwargs["changed"].update(changed)
        return {"complete": True}

    monkeypatch.setattr(semantic_projector, "repair_storage_session_semantic_projection", repair)
    monkeypatch.setattr(session_pubsub, "publish_session_transcript_rewrite", lambda **_kwargs: None)
    monkeypatch.setattr("zerg.services.storage_session_titles.request_storage_title_reconcile", lambda: None)
    projector = semantic_projector.SemanticV2Projector(catalog=Catalog(), render_workers=object(), raw_workers=object())
    await projector._project(session_id=session_id)
    assert queue.calls == ([] if expected is None else [(session_id, expected)])


@pytest.mark.asyncio
async def test_a_finished_send_enqueues_from_its_prompt(monkeypatch, queue):
    import zerg.services.catalogd_supervisor as supervisor
    from zerg.services.catalog_write_retry import finish_input_receipt

    session_id = str(uuid4())
    linked_at = datetime(2026, 12, 11, 12, 0, tzinfo=UTC)

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "session.input.finish.v2"
            return {
                "receipt": {
                    "session_id": session_id,
                    "created_at": (linked_at - timedelta(seconds=3)).isoformat(),
                    "durable_event_at": None,
                }
            }

    monkeypatch.setattr(supervisor, "get_catalogd_client", lambda: Catalog())
    await finish_input_receipt(receipt_id="r1", delivery_request_id="d1", status="failed", error="offline")
    assert queue.calls == [(session_id, place_at(linked_at - timedelta(seconds=3)))]


@pytest.mark.asyncio
async def test_a_console_turn_that_failed_to_start_and_a_stop_notice_enqueue(queue):
    from zerg.services import console_turns

    session_id = uuid4()

    class Catalog:
        def __init__(self) -> None:
            self.methods: list[str] = []

        async def call(self, method, params, **_kwargs):
            self.methods.append(method)
            return {}

    catalog = Catalog()
    await console_turns._mark_catalog_start_failed(
        catalog,
        owner_id=1,
        turn_id=uuid4(),
        run_id=uuid4(),
        session_id=session_id,
        thread_id=uuid4(),
        provider="codex",
        device_id="cinder",
        error="timed out",
    )
    assert queue.calls == [(str(session_id), CURRENT_TURN)]

    queue.calls.clear()
    await console_turns._record_invocation_close_from_reply(
        catalog,
        session_id=session_id,
        parked={"thread_id": str(uuid4()), "run_id": str(uuid4())},
        provider="codex",
        device_id="cinder",
        result={"invocation_id": "inv-1", "stopped": [{"pid": 1}]},
        cleanup=None,
    )
    assert catalog.methods[-1] == "session.runtime.apply.v2"
    [(enqueued, place)] = queue.calls
    assert enqueued == str(session_id) and place is not None and place < CURRENT_TURN


def test_a_run_end_crash_close_or_stop_notice_enqueues_from_when_it_happened(queue):
    from zerg.routers.runtime import _enqueue_transcript_events

    session_id = str(uuid4())
    ended_at = datetime(2026, 12, 11, 12, 0, tzinfo=UTC)
    events = [
        SimpleNamespace(kind="progress_signal", occurred_at=ended_at - timedelta(minutes=5)),
        SimpleNamespace(kind="terminal_signal", occurred_at=ended_at),
        SimpleNamespace(kind="invocation_closed", occurred_at=ended_at + timedelta(seconds=1)),
    ]
    other = str(uuid4())
    _enqueue_transcript_events({session_id: events, other: [events[0]]})
    assert queue.calls == [(session_id, place_at(ended_at))]


def test_a_runtime_batch_mixing_aware_and_naive_times_is_not_failed_by_its_hook(queue):
    """The batch is already applied when the hook runs: its min() raising must not reach the route."""
    from zerg.routers.runtime import _enqueue_transcript_events

    events = [
        SimpleNamespace(kind="terminal_signal", occurred_at=datetime(2026, 12, 11, 12, 0, tzinfo=UTC)),
        SimpleNamespace(kind="invocation_closed", occurred_at=datetime(2026, 12, 11, 12, 1)),  # noqa: DTZ001 - naive on purpose
    ]
    _enqueue_transcript_events({str(uuid4()): events})
    assert queue.calls == []


@pytest.mark.asyncio
async def test_a_machine_sleep_enqueues_every_session_working_across_it(monkeypatch, queue, tmp_path):
    from zerg.catalogd.models import StorageSession
    from zerg.catalogd.schema import create_catalog_engine
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.models.live_store import LiveSessionCatalog
    from zerg.routers import agents_machine_presence as presence

    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    slept_at = datetime(2026, 12, 11, 3, 0, tzinfo=UTC)
    woke_at = slept_at + timedelta(hours=2)
    working, idle_before, other_machine = uuid4(), uuid4(), uuid4()
    now = datetime.now(UTC)
    with engine.begin() as connection:
        for session_id, device, last_activity in (
            (working, "cinder", slept_at + timedelta(hours=3)),
            (idle_before, "cinder", slept_at - timedelta(hours=1)),
            (other_machine, "wisp", slept_at + timedelta(hours=3)),
        ):
            connection.execute(
                StorageSession.__table__.insert().values(
                    session_id=str(session_id),
                    tenant_id="default",
                    owner_id="7",
                    provider="codex",
                    environment="local",
                    machine_id=device,
                    started_at=slept_at - timedelta(days=1),
                    last_activity_at=last_activity,
                    transcript_revision=1,
                    raw_state="durable",
                    render_state="ready",
                    media_state="complete",
                    origin_kind="shadow",
                    hidden_from_default_timeline=0,
                    commit_seq=1,
                    created_at=now,
                    updated_at=now,
                )
            )
            connection.execute(
                LiveSessionCatalog.__table__.insert().values(
                    session_id=str(session_id),
                    provider="codex",
                    environment="production",
                    device_id=device,
                    started_at=slept_at - timedelta(days=1),
                    last_activity_at=last_activity,
                )
            )

    engine.dispose()
    # The real catalogd handler: the sessions are read after the sleeps' write commits.
    socket_dir = Path("/tmp") / f"lhcd-mt-sleeps-{uuid4().hex[:12]}"
    socket_dir.mkdir(mode=0o700)
    daemon = CatalogDaemon(database_path=tmp_path / "catalog.db", socket_path=socket_dir / "catalogd.sock")
    await daemon.start()
    client = CatalogClient(socket_dir / "catalogd.sock")
    try:
        monkeypatch.setattr(presence, "_catalog_call", client.call)
        monkeypatch.setattr(presence, "_machine_presence_identity", lambda *_args: (7, "cinder"))
        report = presence.MachineSleepsIn(sleeps=[{"slept_at": slept_at, "woke_at": woke_at}])
        response = await presence.record_machine_sleeps(report, request=None, db=None, token=None)
        assert response.recorded == 1
        assert queue.calls == [(str(working), place_at(slept_at))]
        assert UUID(queue.calls[0][0]) == working

        # The engine reports a sleep again until it hears back: nothing new recorded, nothing enqueued.
        queue.calls.clear()
        again = await presence.record_machine_sleeps(report, request=None, db=None, token=None)
        assert again.recorded == 0 and queue.calls == []
        repeat = await client.call(
            "machine.sleeps.record.v2",
            {
                "owner_id": 7,
                "device_id": "cinder",
                "sleeps": [{"slept_at": slept_at.isoformat(), "woke_at": woke_at.isoformat()}],
                "received_at": now.isoformat(),
            },
        )
        assert repeat["recorded"] == 0 and repeat["affected_session_ids"] == [] and "new_sleeps" not in repeat
    finally:
        await client.close()
        await daemon.close()
        for path in socket_dir.iterdir():
            path.unlink(missing_ok=True)
        socket_dir.rmdir()
