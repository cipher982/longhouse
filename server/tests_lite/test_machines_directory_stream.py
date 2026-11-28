"""Machine directory push: registry transitions wake the stream, the stream sends what changed."""

from __future__ import annotations

import asyncio
import json

import pytest

import zerg.services.machine_control_channel as machine_control_channel
import zerg.services.machines_directory_stream as machines_directory_stream
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.machine_control_channel import MachineControlChannelRegistry
from zerg.services.session_pubsub import TOPIC_MACHINES
from zerg.services.session_pubsub import get_pubsub
from zerg.services.session_pubsub import publish_machines_update
from zerg.services.session_pubsub import reset_pubsub_for_test

OWNER = 7
OTHER_OWNER = 8


class _FakeWebSocket:
    async def send_json(self, message):
        return None


class _Request:
    def __init__(self) -> None:
        self.closed = False

    async def is_disconnected(self) -> bool:
        return self.closed


@pytest.fixture
def registry(monkeypatch):
    reset_pubsub_for_test()
    fresh = MachineControlChannelRegistry()
    monkeypatch.setattr(machine_control_channel, "_registry", fresh)
    yield fresh
    reset_pubsub_for_test()


async def _register(registry: MachineControlChannelRegistry, *, owner_id: int = OWNER, device_id: str = "cinder", **kwargs):
    websocket = kwargs.pop("websocket", None) or _FakeWebSocket()
    await registry.register(
        owner_id=owner_id,
        device_id=device_id,
        machine_name=device_id,
        engine_build="build-1",
        supports=kwargs.pop("supports", ["codex.turn_start"]),
        provider_readiness=kwargs.pop("provider_readiness", None),
        websocket=websocket,
    )
    return websocket


def _wakes() -> list[dict]:
    with get_pubsub().subscribe(TOPIC_MACHINES, since_seq=0) as subscription:
        return [message.payload for message in subscription.drain_nowait_messages()]


def test_registry_wakes_machines_on_connect_capability_change_and_disconnect_only(registry):
    async def run():
        websocket = await _register(registry)
        await registry.mark_seen(owner_id=OWNER, device_id="cinder")
        # The engine repeating the readiness it already reported moves nothing.
        await registry.update_capabilities(
            owner_id=OWNER,
            device_id="cinder",
            websocket=websocket,
            supports=["codex.turn_start"],
            provider_readiness=None,
        )
        await registry.update_capabilities(
            owner_id=OWNER,
            device_id="cinder",
            websocket=websocket,
            supports=None,
            provider_readiness={"codex": {"state": "not_authenticated"}},
        )
        # Another socket's frames never touch this machine's entry.
        await registry.update_capabilities(
            owner_id=OWNER,
            device_id="cinder",
            websocket=_FakeWebSocket(),
            supports=[],
            provider_readiness=None,
        )
        await registry.unregister(owner_id=OWNER, device_id="cinder", websocket=_FakeWebSocket())
        await registry.unregister(owner_id=OWNER, device_id="cinder", websocket=websocket)

    asyncio.run(run())

    wakes = _wakes()
    assert [(wake["owner_id"], wake["device_id"], wake["reason"]) for wake in wakes] == [
        (OWNER, "cinder", "connected"),
        (OWNER, "cinder", "capabilities"),
        (OWNER, "cinder", "disconnected"),
    ]
    assert all(wake["kind"] == "machines" for wake in wakes)


async def _next(stream, *, timeout: float = 2.0) -> dict:
    return await asyncio.wait_for(stream.__anext__(), timeout=timeout)


def _machines(event: dict) -> list[dict]:
    assert event["event"] == "machines"
    return json.loads(event["data"])["machines"]


def test_stream_sends_snapshot_then_only_real_changes_for_its_owner(registry):
    enrollments = {
        OWNER: [{"device_id": "cinder", "machine_name": "cinder", "last_used_at": "2026-11-28T10:00:00Z"}],
        OTHER_OWNER: [],
    }

    async def run():
        request = _Request()
        stream = machines_directory_stream.stream_machines_directory(
            request,
            owner_id=OWNER,
            read_enrollments=lambda owner_id: enrollments[owner_id],
        )

        snapshot = await _next(stream)
        epoch, _, seq = snapshot["id"].rpartition(":")
        assert epoch == get_pubsub().stream_epoch and seq.isdigit()
        [offline] = _machines(snapshot)
        assert (offline["device_id"], offline["online"]) == ("cinder", False)

        pending = asyncio.ensure_future(stream.__anext__())
        # Another owner's machine and a wake that changes nothing send nothing.
        await _register(registry, owner_id=OTHER_OWNER, device_id="other-box")
        publish_machines_update(owner_id=OWNER, device_id="cinder", reason="connected")
        await asyncio.sleep(0.2)
        assert not pending.done()

        websocket = await _register(registry)
        online = _machines(await asyncio.wait_for(pending, timeout=2.0))
        assert [(machine["device_id"], machine["online"]) for machine in online] == [("cinder", True)]
        assert online[0]["launch"]["providers"] == [{"provider": "codex"}]

        # A heartbeat moves last_seen_at only: no wake, and a later no-op wake
        # still sends nothing.
        pending = asyncio.ensure_future(stream.__anext__())
        await registry.mark_seen(owner_id=OWNER, device_id="cinder")
        publish_machines_update(owner_id=OWNER, device_id="cinder", reason="connected")
        await asyncio.sleep(0.2)
        assert not pending.done()

        await registry.update_capabilities(
            owner_id=OWNER,
            device_id="cinder",
            websocket=websocket,
            supports=None,
            provider_readiness={"codex": {"state": "not_authenticated", "remediation": "codex login"}},
        )
        [signed_out] = _machines(await asyncio.wait_for(pending, timeout=2.0))
        assert signed_out["launch"]["blocked_by"] == "providers_not_ready"

        await registry.unregister(owner_id=OWNER, device_id="cinder", websocket=websocket)
        [gone] = _machines(await _next(stream))
        assert gone["online"] is False

        request.closed = True
        await stream.aclose()

    asyncio.run(run())


def test_stream_retries_a_failed_snapshot_read_without_a_wake(registry, monkeypatch):
    monkeypatch.setattr(machines_directory_stream, "_POLL_TIMEOUT_SECS", 0.01)
    reads = 0

    def read_enrollments(_owner_id):
        nonlocal reads
        reads += 1
        if reads == 1:
            raise CatalogReadError("catalog_busy", "catalog lane full")
        return []

    async def run():
        request = _Request()
        stream = machines_directory_stream.stream_machines_directory(request, owner_id=OWNER, read_enrollments=read_enrollments)
        snapshot = await _next(stream)
        request.closed = True
        await stream.aclose()
        return snapshot

    assert _machines(asyncio.run(run())) == []
    assert reads == 2
