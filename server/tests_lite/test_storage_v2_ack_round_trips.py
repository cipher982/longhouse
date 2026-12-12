"""How many catalogd round trips one storage-v2 envelope costs before its ack.

The ack path is the Machine Agent's shipping latency: every serial catalogd
call before the response is a full trip through the API's client, the socket
and catalogd's dispatcher, and the read and write lanes it lands on are shared
with every other reader. This drives the real route against a real catalogd on
a temp catalog, with real device-token authentication, and counts what each
envelope asks of catalogd.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import os
import secrets
import time
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import httpx
import pytest
from fastapi import FastAPI

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.auth.catalog_gateway as catalog_gateway
import zerg.dependencies.agents_auth as agents_auth
import zerg.routers.agents_storage_v2 as storage_router
from zerg.catalogd.client import CatalogClient
from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon
from zerg.config import get_settings
from zerg.services.raw_object_workers import RawObjectWorkerPool
from zerg.services.session_pubsub import reset_pubsub_for_test
from zerg.storage_v2.contracts import EnvelopeIdentity
from zerg.storage_v2.contracts import envelope_id
from zerg.storage_v2.contracts import hash_records
from zerg.storage_v2.render_objects import seal_render_object

MACHINE_ID = "cinder"


class _InlineRenderPool:
    def __init__(self, root: Path) -> None:
        self.root = root

    async def seal(self, spec, *, lane):
        return seal_render_object(self.root, spec)


def _record(*, role: str, text: str) -> bytes:
    return (json.dumps({"type": role, "message": {"role": role, "content": text}}, separators=(",", ":")) + "\n").encode()


def envelope_payload(
    *,
    tenant_id: str,
    session_id: UUID,
    epoch: UUID,
    generation: UUID,
    provider: str,
    range_start: int,
    ordinal: int,
    role: str,
    text: str,
) -> tuple[dict, int]:
    data = _record(role=role, text=text)
    range_end = range_start + len(data)
    identity = EnvelopeIdentity(
        tenant_id=tenant_id,
        machine_id=MACHINE_ID,
        provider=provider,
        opaque_source_id="session.jsonl",
        source_epoch=epoch,
        range_kind="byte_offset",
        range_start=range_start,
        range_end=range_end,
        record_hashes=hash_records((data,)),
    )
    payload = {
        "protocol_version": 2,
        "tenant_id": tenant_id,
        "machine_id": MACHINE_ID,
        "session_id": str(session_id),
        "provider": provider,
        "opaque_source_id": "session.jsonl",
        "source_epoch": str(epoch),
        "predecessor_source_epoch": None,
        "epoch_opened_at": "2026-11-29T12:00:00+00:00",
        "range_kind": "byte_offset",
        "range_start": range_start,
        "range_end": range_end,
        "render": {
            "generation_id": str(generation),
            "parser_revision": "engine-parser-v2",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    "event_id": f"event-{ordinal}",
                    "order_time_us": 1_764_417_600_000_000 + ordinal,
                    "source_position": range_start,
                    "event_subordinal": 0,
                    "role": role,
                    "content_text": text,
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 0,
                }
            ],
        },
        "media": [],
        "session": {
            "environment": "local",
            "project": "longhouse",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "git_branch": "main",
            "started_at": "2026-11-29T11:00:00+00:00",
            "last_activity_at": "2026-11-29T12:00:00+00:00",
            "ended_at": None,
            "origin_kind": "shadow",
            "hidden_from_default_timeline": False,
            "launch_actor": None,
            "launch_surface": None,
        },
        "records": [{"source_position": range_start, "data_b64": base64.b64encode(data).decode("ascii")}],
        "expected_envelope_id": envelope_id(identity),
    }
    return payload, range_end


class RpcCounter:
    """Every catalogd call and every socket the API opens to catalogd, per envelope."""

    def __init__(self) -> None:
        self.calls: list[str] = []
        self.connections = 0

    def take(self) -> tuple[list[str], int]:
        calls, connections = self.calls, self.connections
        self.calls, self.connections = [], 0
        return calls, connections


async def _open_stack(monkeypatch, root: Path):
    socket_path = root / "catalogd.sock"
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=socket_path)
    await daemon.start()
    # As the API's supervised client is built (catalogd_supervisor).
    catalog = CatalogClient(socket_path, reuse_connections=True)
    workers = RawObjectWorkerPool(root / "objects", live_workers=1, repair_workers=1, queue_multiplier=4)
    await workers.start()
    counter = RpcCounter()

    real_call = catalog.call

    async def counting_call(method, params=None, **kwargs):
        counter.calls.append(method)
        return await real_call(method, params, **kwargs)

    monkeypatch.setattr(catalog, "call", counting_call)
    real_open = asyncio.open_unix_connection

    async def counting_open(*args, **kwargs):
        counter.connections += 1
        return await real_open(*args, **kwargs)

    monkeypatch.setattr(asyncio, "open_unix_connection", counting_open)
    real_sync = catalog_gateway.call_catalogd_sync

    def counting_sync(socket, method, **kwargs):
        counter.calls.append(method)
        counter.connections += 1
        return real_sync(socket, method, **kwargs)

    monkeypatch.setattr(catalog_gateway, "call_catalogd_sync", counting_sync)
    monkeypatch.setattr(catalog_gateway, "catalogd_paths", lambda: (root / "catalog.db", socket_path))
    # Production authentication: the device token resolves through catalogd.
    monkeypatch.setattr(agents_auth, "live_store_configured", lambda: True)
    monkeypatch.setattr(
        agents_auth,
        "get_settings",
        lambda: SimpleNamespace(testing=False, auth_disabled=False, single_tenant=True, environment="test"),
    )
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: _InlineRenderPool(root / "objects"))
    agents_auth.invalidate_device_token_cache()
    storage_router.reset_ingest_caches_for_test()

    user = await real_call(
        "auth.user.resolve_local.v2",
        {
            "email": "owner@example.com",
            "provider": "local",
            "provider_user_id": "owner@example.com",
            "role": "ADMIN",
            "adopt_existing": False,
            "require_email_match": False,
            "max_users": None,
            "promote_role": True,
        },
    )
    owner_id = int(user["user"]["id"])
    token = f"zdt_{secrets.token_urlsafe(32)}"
    await real_call(
        "auth.device.create.v2",
        {
            "owner_id": owner_id,
            "token_id": str(uuid4()),
            "device_id": MACHINE_ID,
            "token_hash": hashlib.sha256(token.encode()).hexdigest(),
        },
    )
    app = FastAPI()
    app.include_router(storage_router.router)
    reset_pubsub_for_test()
    return SimpleNamespace(daemon=daemon, catalog=catalog, workers=workers, counter=counter, app=app, token=token)


async def _close_stack(stack) -> None:
    reset_pubsub_for_test()
    await stack.workers.close()
    await stack.catalog.close()
    await stack.daemon.close()


async def ship_session(stack, *, provider: str, envelopes: int, user_every: int = 0) -> list[dict]:
    """Ship one session's envelopes in order; return per-envelope cost."""

    tenant_id = get_settings().archive_primary_tenant_id
    session_id, epoch, generation = uuid4(), uuid4(), uuid4()
    position = 0
    results: list[dict] = []
    stack.counter.take()
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=stack.app), base_url="http://test") as client:
        for ordinal in range(envelopes):
            role = "user" if user_every and ordinal % user_every == 0 else "assistant"
            payload, position = envelope_payload(
                tenant_id=tenant_id,
                session_id=session_id,
                epoch=epoch,
                generation=generation,
                provider=provider,
                range_start=position,
                ordinal=ordinal,
                role=role,
                text=f"{role} message {ordinal}",
            )
            started = time.perf_counter()
            response = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live", "X-Agents-Token": stack.token},
            )
            elapsed_ms = (time.perf_counter() - started) * 1000
            assert response.status_code == 200, response.text
            assert response.json()["envelope_id"] == payload["expected_envelope_id"]
            calls, connections = stack.counter.take()
            results.append({"calls": calls, "connections": connections, "ms": elapsed_ms, "payload": payload})
    return results


@pytest.mark.asyncio
@pytest.mark.parametrize("provider", ["claude", "codex"])
async def test_a_continuing_envelope_costs_one_catalogd_round_trip(monkeypatch, provider):
    with TemporaryDirectory(prefix="lh-ack-", dir="/tmp") as tempdir:
        stack = await _open_stack(monkeypatch, Path(tempdir))
        try:
            results = await ship_session(stack, provider=provider, envelopes=4, user_every=2)
            first, *rest = results
            # The first envelope of a new epoch authenticates the device and
            # asks whether the epoch may open; it cannot exist yet, so nothing
            # asks whether the envelope does.
            assert first["calls"] == [
                "auth.device.resolve.v2",
                "storage.source_epoch.precheck.v2",
                "storage.raw_object.commit.v2",
            ]
            # Then: one commit per envelope, on a reused socket, including the
            # envelopes with user events (their input links ride the commit).
            for result in rest:
                assert result["calls"] == ["storage.raw_object.commit.v2"]
                assert result["connections"] == 0
        finally:
            await _close_stack(stack)


@pytest.mark.asyncio
async def test_a_user_event_links_its_delivered_send_inside_the_commit(monkeypatch):
    with TemporaryDirectory(prefix="lh-ack-link-", dir="/tmp") as tempdir:
        stack = await _open_stack(monkeypatch, Path(tempdir))
        try:
            tenant_id = get_settings().archive_primary_tenant_id
            session_id, epoch, generation = uuid4(), uuid4(), uuid4()
            await stack.catalog.call(
                "session.input.receipt.upsert.v2",
                {
                    "receipt": {
                        "owner_id": 1,
                        "session_id": str(session_id),
                        "provider": "codex",
                        "text": "ship it",
                        "intent": "auto",
                        "status": "delivered",
                        "client_request_id": "ios-req-1",
                        "delivery_request_id": None,
                        "device_id": MACHINE_ID,
                        "thread_id": None,
                        "control_command_id": None,
                        "archive_session_input_id": None,
                        "enqueue_archive_projection": False,
                        "error": None,
                        "expires_at": None,
                    }
                },
            )
            payload, _end = envelope_payload(
                tenant_id=tenant_id,
                session_id=session_id,
                epoch=epoch,
                generation=generation,
                provider="codex",
                range_start=0,
                ordinal=0,
                role="user",
                text="ship it",
            )
            payload["render"]["records"][0]["order_time_us"] = int(time.time() * 1_000_000)
            stack.counter.take()
            async with httpx.AsyncClient(transport=httpx.ASGITransport(app=stack.app), base_url="http://test") as client:
                response = await client.post(
                    "/agents/storage/v2/envelopes",
                    json=payload,
                    headers={"X-Longhouse-Storage-Lane": "live", "X-Agents-Token": stack.token},
                )
            assert response.status_code == 200, response.text
            calls, _connections = stack.counter.take()
            assert "session.input.link_events.v2" not in calls
            assert calls[-1] == "storage.raw_object.commit.v2"
            listed = await stack.catalog.call("session.input.receipts.list.v2", {"session_id": str(session_id)})
            assert [(row["client_request_id"], row["durable_event_id"]) for row in listed["receipts"]] == [("ios-req-1", "event-0")]
        finally:
            await _close_stack(stack)


@pytest.mark.asyncio
async def test_a_continuation_already_committed_elsewhere_gets_the_stored_receipt(monkeypatch):
    """Skipping the exists check never changes the answer, only the work.

    Another API process (a warm handoff) or a racing retry can commit the next
    range without this process knowing. The commit answers that exact replay
    with the stored receipt, and sealing is content-addressed, so nothing new
    lands on disk.
    """

    with TemporaryDirectory(prefix="lh-ack-race-", dir="/tmp") as tempdir:
        root = Path(tempdir)
        stack = await _open_stack(monkeypatch, root)
        try:
            results = await ship_session(stack, provider="codex", envelopes=2)
            first, second = results
            files_before = sorted(path for path in (root / "objects").rglob("*") if path.is_file())
            # This process forgets it committed the second envelope, as if
            # another process had: the second now continues the first.
            epoch = first["payload"]["source_epoch"]
            storage_router._ingest_epochs[storage_router._epoch_key(stack.catalog, epoch)] = first["payload"]["range_end"]
            async with httpx.AsyncClient(transport=httpx.ASGITransport(app=stack.app), base_url="http://test") as client:
                replay = await client.post(
                    "/agents/storage/v2/envelopes",
                    json=second["payload"],
                    headers={"X-Longhouse-Storage-Lane": "live", "X-Agents-Token": stack.token},
                )
            assert replay.status_code == 200, replay.text
            calls, _connections = stack.counter.take()
            assert calls == ["storage.raw_object.commit.v2"]
            exists = await stack.catalog.call(
                "storage.raw_object.exists.batch.v2", {"envelope_ids": [second["payload"]["expected_envelope_id"]]}
            )
            assert replay.json() == exists["objects"][0]["receipt"]
            assert sorted(path for path in (root / "objects").rglob("*") if path.is_file()) == files_before
        finally:
            await _close_stack(stack)


@pytest.mark.asyncio
async def test_resent_envelopes_are_answered_from_the_exists_check(monkeypatch):
    """Resent envelopes (a lost ack, or a restarted Machine Agent re-shipping a
    run) are looked up, not resealed: a replay never counts as the end of this
    process's commits, so the one after it is looked up too."""

    with TemporaryDirectory(prefix="lh-ack-replay-", dir="/tmp") as tempdir:
        stack = await _open_stack(monkeypatch, Path(tempdir))
        try:
            results = await ship_session(stack, provider="codex", envelopes=3)
            storage_router.reset_ingest_caches_for_test()  # a restarted API process
            async with httpx.AsyncClient(transport=httpx.ASGITransport(app=stack.app), base_url="http://test") as client:
                for result in results:
                    replay = await client.post(
                        "/agents/storage/v2/envelopes",
                        json=result["payload"],
                        headers={"X-Longhouse-Storage-Lane": "live", "X-Agents-Token": stack.token},
                    )
                    assert replay.status_code == 200, replay.text
                    assert replay.json()["envelope_id"] == result["payload"]["expected_envelope_id"]
                    calls, _connections = stack.counter.take()
                    assert "storage.raw_object.exists.batch.v2" in calls
                    assert "storage.raw_object.commit.v2" not in calls
        finally:
            await _close_stack(stack)
