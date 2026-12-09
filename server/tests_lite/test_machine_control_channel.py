from __future__ import annotations

import asyncio

import uuid
from types import SimpleNamespace

from zerg.services.machine_control_channel import CLOSE_DEVICE_TAKEN
from zerg.services.machine_control_channel import MachineControlChannelRegistry


class _FakeWebSocket:
    def __init__(self):
        self.sent: list[dict[str, object]] = []
        self.closed: tuple[int, str] | None = None

    async def send_json(self, message):
        self.sent.append(message)

    async def close(self, code=1000, reason=""):
        self.closed = (code, reason)


async def _wait_for_sent(websocket: _FakeWebSocket) -> dict[str, object]:
    for _ in range(20):
        if websocket.sent:
            return websocket.sent[0]
        await asyncio.sleep(0)
    raise AssertionError("expected a command frame to be sent")


def test_machine_control_registry_round_trips_command_result():
    async def _run():
        registry = MachineControlChannelRegistry()
        websocket = _FakeWebSocket()
        await registry.register(
            owner_id=7,
            device_id="cinder",
            machine_name="cinder",
            engine_build="abc123",
            supports=["codex.send"],
            websocket=websocket,
        )

        task = asyncio.create_task(
            registry.send_command(
                owner_id=7,
                device_id="cinder",
                session_id="session-1",
                command_type="session.send_text",
                payload={"text": "continue"},
                timeout_secs=1,
                command_id="cmd-1",
            )
        )
        frame = await _wait_for_sent(websocket)
        assert frame == {
            "type": "command",
            "command_id": "cmd-1",
            "session_id": "session-1",
            "command_type": "session.send_text",
            "payload": {"text": "continue"},
        }

        completed = await registry.complete_command(
            {
                "type": "command_result",
                "command_id": "cmd-1",
                "ok": True,
                "result": {"exit_code": 0},
            }
        )
        response = await task

        assert completed is True
        assert response.transport_ok is True
        assert response.message is not None
        assert response.message["ok"] is True

    asyncio.run(_run())


def test_machine_control_registry_rejects_result_from_wrong_connection():
    async def _run():
        registry = MachineControlChannelRegistry()
        websocket = _FakeWebSocket()
        await registry.register(
            owner_id=7,
            device_id="cinder",
            machine_name="cinder",
            engine_build="abc123",
            supports=["codex.send"],
            websocket=websocket,
        )

        task = asyncio.create_task(
            registry.send_command(
                owner_id=7,
                device_id="cinder",
                session_id="session-1",
                command_type="session.send_text",
                payload={"text": "continue"},
                timeout_secs=1,
                command_id="cmd-owner-bound",
            )
        )
        await _wait_for_sent(websocket)

        rejected = await registry.complete_command(
            {
                "type": "command_result",
                "command_id": "cmd-owner-bound",
                "ok": True,
                "result": {"exit_code": 0},
            },
            owner_id=99,
            device_id="other-machine",
        )
        assert rejected is False
        assert task.done() is False

        completed = await registry.complete_command(
            {
                "type": "command_result",
                "command_id": "cmd-owner-bound",
                "ok": True,
                "result": {"exit_code": 0},
            },
            owner_id=7,
            device_id="cinder",
        )
        response = await task

        assert completed is True
        assert response.transport_ok is True

    asyncio.run(_run())


def test_machine_control_registry_reuses_inflight_command_id():
    async def _run():
        registry = MachineControlChannelRegistry()
        websocket = _FakeWebSocket()
        await registry.register(
            owner_id=7,
            device_id="cinder",
            machine_name="cinder",
            engine_build="abc123",
            supports=["codex.send"],
            websocket=websocket,
        )

        task_one = asyncio.create_task(
            registry.send_command(
                owner_id=7,
                device_id="cinder",
                session_id="session-1",
                command_type="session.send_text",
                payload={"text": "continue"},
                timeout_secs=1,
                command_id="cmd-shared",
            )
        )
        task_two = asyncio.create_task(
            registry.send_command(
                owner_id=7,
                device_id="cinder",
                session_id="session-1",
                command_type="session.send_text",
                payload={"text": "continue"},
                timeout_secs=1,
                command_id="cmd-shared",
            )
        )
        await _wait_for_sent(websocket)
        await asyncio.sleep(0)
        assert len(websocket.sent) == 1

        completed = await registry.complete_command(
            {
                "type": "command_result",
                "command_id": "cmd-shared",
                "ok": True,
                "result": {"exit_code": 0},
            },
            owner_id=7,
            device_id="cinder",
        )
        response_one, response_two = await asyncio.gather(task_one, task_two)

        assert completed is True
        assert response_one.transport_ok is True
        assert response_two.transport_ok is True
        assert response_one.message == response_two.message

    asyncio.run(_run())


def test_machine_control_registry_fails_inflight_command_on_disconnect():
    """A Machine Agent that disconnects mid-command must fail the pending send.

    This is the most plausible "no babysitting" steer-loop failure: the engine
    drops its control WebSocket while a send_text is in flight. The pending
    future must resolve to transport_ok=False rather than hanging until timeout,
    so the API can surface a clean error and not mark the input delivered.
    """

    async def _run():
        registry = MachineControlChannelRegistry()
        websocket = _FakeWebSocket()
        await registry.register(
            owner_id=7,
            device_id="cinder",
            machine_name="cinder",
            engine_build="abc123",
            supports=["codex.send"],
            websocket=websocket,
        )

        task = asyncio.create_task(
            registry.send_command(
                owner_id=7,
                device_id="cinder",
                session_id="session-1",
                command_type="session.send_text",
                payload={"text": "continue"},
                timeout_secs=30,
                command_id="cmd-disconnect",
            )
        )
        await _wait_for_sent(websocket)

        # Engine drops the control channel while the command is still pending.
        unregistered = await registry.unregister(owner_id=7, device_id="cinder", websocket=websocket)
        response = await task

        assert unregistered is True
        assert response.transport_ok is False
        assert response.error == "Machine control channel disconnected"
        # The device is gone; a late result for the dropped command is rejected.
        completed = await registry.complete_command(
            {
                "type": "command_result",
                "command_id": "cmd-disconnect",
                "ok": True,
                "result": {"exit_code": 0},
            }
        )
        assert completed is False

    asyncio.run(_run())


def test_machine_control_registry_fails_inflight_command_on_reconnect_replace():
    """A reconnecting Machine Agent replaces the channel and fails old pending sends.

    If the engine reconnects (new WebSocket for the same owner/device) while a
    command is in flight on the prior connection, the stale pending command must
    fail rather than wait for a result that will never arrive on the old socket.
    """

    async def _run():
        registry = MachineControlChannelRegistry()
        first_socket = _FakeWebSocket()
        await registry.register(
            owner_id=7,
            device_id="cinder",
            machine_name="cinder",
            engine_build="abc123",
            supports=["codex.send"],
            websocket=first_socket,
        )

        task = asyncio.create_task(
            registry.send_command(
                owner_id=7,
                device_id="cinder",
                session_id="session-1",
                command_type="session.send_text",
                payload={"text": "continue"},
                timeout_secs=30,
                command_id="cmd-replaced",
            )
        )
        await _wait_for_sent(first_socket)

        # Engine reconnects: same owner/device, fresh socket replaces the old one.
        second_socket = _FakeWebSocket()
        await registry.register(
            owner_id=7,
            device_id="cinder",
            machine_name="cinder",
            engine_build="abc123",
            supports=["codex.send"],
            websocket=second_socket,
        )
        response = await task

        assert response.transport_ok is False
        assert response.error == "Machine control channel was replaced"
        assert registry.is_online(owner_id=7, device_id="cinder") is True

    asyncio.run(_run())


def test_machine_control_registry_reports_offline_device():
    async def _run():
        registry = MachineControlChannelRegistry()
        response = await registry.send_command(
            owner_id=7,
            device_id="missing",
            session_id="session-1",
            command_type="session.send_text",
            payload={"text": "continue"},
            timeout_secs=1,
        )

        assert response.transport_ok is False
        assert response.error == "Machine Agent control channel is offline"

    asyncio.run(_run())


def test_machine_readiness_preserves_last_auth_failure_and_probe_state():
    async def _run():
        registry = MachineControlChannelRegistry()
        websocket = _FakeWebSocket()
        await registry.register(
            owner_id=7,
            device_id="cinder",
            machine_name="cinder",
            engine_build="abc123",
            supports=["codex.turn_start"],
            provider_readiness={
                "codex": {
                    "state": "auth_failed",
                    "probe_state": "ready",
                    "auth_failure_reason": "provider_auth_invalid",
                    "remediation": "Sign in to codex on this machine",
                }
            },
            websocket=websocket,
        )

        assert registry.provider_readiness_state(owner_id=7, device_id="cinder", provider="codex") == {
            "state": "auth_failed",
            "probe_state": "ready",
            "auth_failure_reason": "provider_auth_invalid",
            "remediation": "Sign in to codex on this machine",
        }

    asyncio.run(_run())


def test_capability_wait_rides_out_a_machine_agent_reconnect():
    # 2026-12-06: a Console send landed in the 0.4 s between cube-ws dropping
    # its control channel and registering again after a Runtime Host restart.
    async def _run():
        registry = MachineControlChannelRegistry()

        async def reconnect():
            await asyncio.sleep(0.05)
            await registry.register(
                owner_id=7,
                device_id="cube-ws",
                machine_name="cube-ws",
                engine_build="abc123",
                supports=["codex.turn_start"],
                websocket=_FakeWebSocket(),
            )

        reconnecting = asyncio.create_task(reconnect())
        ready = await registry.wait_supports(owner_id=7, device_id="cube-ws", capability="codex.turn_start", timeout=2)
        await reconnecting
        assert ready is True
        # A machine that does not come back, or never serves the capability, still fails within the grace.
        assert await registry.wait_supports(owner_id=7, device_id="cinder", capability="codex.turn_start", timeout=0.05) is False
        assert await registry.wait_supports(owner_id=7, device_id="cube-ws", capability="pi.turn_start", timeout=0.05) is False

    asyncio.run(_run())


def _register(registry: MachineControlChannelRegistry, websocket) -> object:
    return registry.register(
        owner_id=7,
        device_id="cube-ws",
        machine_name="cube-ws",
        engine_build="abc123",
        supports=["codex.send"],
        websocket=websocket,
    )


def _send(registry: MachineControlChannelRegistry, command_id: str):
    return registry.send_command(
        owner_id=7,
        device_id="cube-ws",
        session_id="session-1",
        command_type="session.send_text",
        payload={"text": "continue"},
        timeout_secs=1,
        command_id=command_id,
    )


def test_command_in_a_reconnect_gap_waits_for_the_next_channel():
    # engine-compat 2026-12-07 (Release run 47940169637): the send landed while
    # the Machine Agent was between two control channels and failed "offline",
    # although the engine was back a moment later.
    async def _run():
        registry = MachineControlChannelRegistry()
        first = _FakeWebSocket()
        await _register(registry, first)
        assert await registry.unregister(owner_id=7, device_id="cube-ws", websocket=first) is True

        second = _FakeWebSocket()
        sending = asyncio.create_task(_send(registry, "cmd-gap"))
        await asyncio.sleep(0.05)
        assert not sending.done()
        await _register(registry, second)
        frame = await _wait_for_sent(second)
        assert frame["command_id"] == "cmd-gap"
        await registry.complete_command({"type": "command_result", "command_id": "cmd-gap", "ok": True}, owner_id=7, device_id="cube-ws")
        response = await sending
        assert response.transport_ok is True
        assert first.sent == []

    asyncio.run(_run())


def test_command_whose_frame_hits_a_closing_socket_goes_to_the_next_channel():
    class _ClosingWebSocket(_FakeWebSocket):
        async def send_json(self, message):
            raise RuntimeError("socket closed")

    async def _run():
        registry = MachineControlChannelRegistry()
        closing = _ClosingWebSocket()
        await _register(registry, closing)
        sending = asyncio.create_task(_send(registry, "cmd-closing"))
        await asyncio.sleep(0.05)
        assert not sending.done()
        await registry.unregister(owner_id=7, device_id="cube-ws", websocket=closing)
        second = _FakeWebSocket()
        await _register(registry, second)
        frame = await _wait_for_sent(second)
        assert frame["command_id"] == "cmd-closing"
        await registry.complete_command(
            {"type": "command_result", "command_id": "cmd-closing", "ok": True}, owner_id=7, device_id="cube-ws"
        )
        assert (await sending).transport_ok is True

    asyncio.run(_run())


def test_command_for_a_machine_that_stays_away_fails_after_the_grace(monkeypatch):
    import zerg.services.machine_control_channel as channel

    monkeypatch.setattr(channel, "CAPABILITY_RECONNECT_GRACE_SECONDS", 0.1)

    async def _run():
        registry = MachineControlChannelRegistry()
        websocket = _FakeWebSocket()
        await _register(registry, websocket)
        await registry.unregister(owner_id=7, device_id="cube-ws", websocket=websocket)
        response = await asyncio.wait_for(_send(registry, "cmd-away"), timeout=2)
        assert response.transport_ok is False
        assert response.delivery_certainty == "not_sent"
        assert response.error == "Machine Agent control channel is offline"

    asyncio.run(_run())


async def _register_cinder(registry, websocket, *, build="abc123", yield_if_connected=False):
    return await registry.register(
        owner_id=7,
        device_id="cinder",
        machine_name="cinder",
        engine_build=build,
        supports=["codex.send"],
        websocket=websocket,
        yield_if_connected=yield_if_connected,
    )


def test_a_second_agent_for_a_machine_replaces_the_first_and_closes_it(caplog):
    """Newest wins, and the replaced agent is told so it stops waiting for commands."""

    async def _run():
        registry = MachineControlChannelRegistry()
        first, second = _FakeWebSocket(), _FakeWebSocket()
        assert await _register_cinder(registry, first, build="old") is True
        with caplog.at_level("WARNING", logger="zerg.services.machine_control_channel"):
            assert await _register_cinder(registry, second, build="new") is True

        assert first.closed is not None and first.closed[0] == CLOSE_DEVICE_TAKEN
        assert second.closed is None
        assert any("replaced by a newer connection" in record.getMessage() for record in caplog.records)

        # Commands go to the newest agent only.
        task = asyncio.create_task(
            registry.send_command(
                owner_id=7,
                device_id="cinder",
                session_id="session-1",
                command_type="session.send_text",
                payload={"text": "follow-up"},
                timeout_secs=1,
                command_id="cmd-after-replace",
            )
        )
        frame = await _wait_for_sent(second)
        assert frame["command_id"] == "cmd-after-replace"
        assert first.sent == []
        task.cancel()

        # The replaced agent's last heartbeat does not vouch for the new one,
        # and its disconnect does not take the new one offline.
        seen = registry.info(owner_id=7, device_id="cinder").last_seen_at
        await registry.mark_seen(owner_id=7, device_id="cinder", websocket=first)
        assert registry.info(owner_id=7, device_id="cinder").last_seen_at == seen
        assert await registry.unregister(owner_id=7, device_id="cinder", websocket=first) is False
        assert registry.is_online(owner_id=7, device_id="cinder") is True

    asyncio.run(_run())


def test_a_yielding_agent_connects_only_when_the_machine_is_free():
    async def _run():
        registry = MachineControlChannelRegistry()
        holder, yielding = _FakeWebSocket(), _FakeWebSocket()
        assert await _register_cinder(registry, holder) is True
        assert await _register_cinder(registry, yielding, yield_if_connected=True) is False
        assert holder.closed is None
        assert registry.info(owner_id=7, device_id="cinder") is not None

        await registry.unregister(owner_id=7, device_id="cinder", websocket=holder)
        assert await _register_cinder(registry, yielding, yield_if_connected=True) is True
        assert registry.is_online(owner_id=7, device_id="cinder") is True

    asyncio.run(_run())


def test_the_control_socket_closes_the_older_of_two_agents_for_one_machine(monkeypatch):
    """Through the real route: a second hello for the machine closes the first socket with 4409."""
    import pytest
    from fastapi.testclient import TestClient
    from starlette.websockets import WebSocketDisconnect

    from zerg.main import app

    device = f"dup-{uuid.uuid4().hex[:8]}"
    monkeypatch.setattr(
        "zerg.routers.agents_control._validate_websocket_device_token",
        lambda websocket: SimpleNamespace(id=1, device_id=device, owner_id=1),
    )
    client = TestClient(app, base_url="http://localhost:8080")
    hello = {"type": "hello", "device_id": device, "machine_name": device, "supports": []}

    def _connect(extra=None):
        socket = client.websocket_connect("/api/agents/control/ws", headers={"X-Agents-Token": "zdt_test"})
        ws = socket.__enter__()
        ws.send_json({**hello, **(extra or {})})
        return socket, ws

    def _read_until_ack(ws):
        while ws.receive_json().get("type") != "hello_ack":
            pass

    first_ctx, first = _connect()
    _read_until_ack(first)
    second_ctx, second = _connect()
    _read_until_ack(second)

    with pytest.raises(WebSocketDisconnect) as closed:
        while True:
            first.receive_json()
    assert closed.value.code == CLOSE_DEVICE_TAKEN

    # The replaced agent asks to come back politely and is turned away.
    third_ctx, third = _connect({"yield": True})
    with pytest.raises(WebSocketDisconnect) as refused:
        while True:
            third.receive_json()
    assert refused.value.code == CLOSE_DEVICE_TAKEN

    # The newest agent still answers heartbeats.
    second.send_json({"type": "heartbeat"})
    while second.receive_json().get("type") != "heartbeat_ack":
        pass
    for ctx in (third_ctx, second_ctx, first_ctx):
        try:
            ctx.__exit__(None, None, None)
        except Exception:  # noqa: BLE001 - already closed by the server
            pass


def test_a_machine_closed_for_the_hosts_own_handoff_still_reads_online_here(monkeypatch):
    """At drain complete this process closes every control socket (1012) for its
    successor. The machine did not go offline: reads still served here kept
    showing "The machine running this session is offline" and disabled Send for
    the seconds before the successor took the channel (rh canary, 2026-12-09)."""

    from zerg.services import machine_control_channel as channel

    published: list[dict[str, object]] = []
    monkeypatch.setattr(channel, "publish_machines_update", lambda **kwargs: published.append(kwargs))

    async def _run():
        registry = MachineControlChannelRegistry()
        websocket = _FakeWebSocket()
        await registry.register(
            owner_id=7, device_id="cinder", machine_name="cinder", engine_build="abc", supports=["claude.turn_start"], websocket=websocket
        )
        published.clear()
        await registry.broadcast_host_lifecycle({"type": "host.lifecycle", "state": "updating"}, close_after=True)
        assert websocket.closed == (1012, "host.lifecycle")
        assert await registry.unregister(owner_id=7, device_id="cinder", websocket=websocket) is True

        assert registry.is_online(owner_id=7, device_id="cinder")
        assert registry.supports(owner_id=7, device_id="cinder", capability="claude.turn_start")
        assert [info.device_id for info in registry.list_for_owner(owner_id=7)] == ["cinder"]
        assert published == []

        # Bounded: a process that stays up does not vouch for it for ever.
        monkeypatch.setattr(channel, "HANDOFF_PRESENCE_SECONDS", -1.0)
        assert not registry.is_online(owner_id=7, device_id="cinder")

    asyncio.run(_run())


def test_after_a_rolled_back_handoff_a_real_disconnect_is_offline(monkeypatch):
    from zerg.services import machine_control_channel as channel

    published: list[dict[str, object]] = []
    monkeypatch.setattr(channel, "publish_machines_update", lambda **kwargs: published.append(kwargs))

    async def _run():
        registry = MachineControlChannelRegistry()
        first = _FakeWebSocket()
        await registry.register(owner_id=7, device_id="cinder", machine_name="cinder", engine_build="abc", supports=[], websocket=first)
        await registry.broadcast_host_lifecycle({"type": "host.lifecycle", "state": "updating"}, close_after=True)
        await registry.unregister(owner_id=7, device_id="cinder", websocket=first)
        # The handoff rolled back; the machine reconnects here and later really drops.
        second = _FakeWebSocket()
        await registry.register(owner_id=7, device_id="cinder", machine_name="cinder", engine_build="abc", supports=[], websocket=second)
        published.clear()
        await registry.unregister(owner_id=7, device_id="cinder", websocket=second)
        assert not registry.is_online(owner_id=7, device_id="cinder")
        assert published and published[-1]["reason"] == "disconnected"

    asyncio.run(_run())
