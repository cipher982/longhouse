from __future__ import annotations

import asyncio
import json
import os
import signal
import subprocess
import sys
import textwrap
import time
from datetime import UTC
from datetime import datetime
from types import SimpleNamespace
from unittest.mock import AsyncMock
from uuid import uuid4

import httpx
import pytest
from starlette.websockets import WebSocketDisconnect

import zerg.services.runtime_admission as admission_module
from zerg.middleware.runtime_write_admission import RuntimeWriteAdmissionMiddleware
from zerg.services.runtime_admission import RuntimeAdmission


def test_a_fresh_runtime_is_open_and_serving() -> None:
    runtime = RuntimeAdmission()

    assert runtime.admission == "open"
    assert not runtime.writes_closing
    lifecycle = runtime.host_lifecycle()
    assert lifecycle["state"] == "serving"
    assert lifecycle["runtime_epoch"] == runtime.runtime_epoch
    assert lifecycle["expected_back_by"] is None and lifecycle["deadline"] is None and lifecycle["cutoff"] is None


@pytest.mark.asyncio
async def test_begin_shutdown_closes_admission_once_with_the_default_horizons() -> None:
    runtime = RuntimeAdmission()
    admitted, _ = await runtime.try_admit(path="background:test")
    assert admitted

    assert runtime.begin_shutdown() is True
    assert runtime.begin_shutdown() is False

    assert runtime.admission == "draining"
    assert runtime.writes_closing
    lifecycle = runtime.host_lifecycle()
    assert lifecycle["state"] == "updating"
    assert lifecycle["attempt_id"] is None and lifecycle["phase"] is None
    horizons = {key: datetime.fromisoformat(lifecycle[key].replace("Z", "+00:00")) for key in ("expected_back_by", "deadline", "cutoff")}
    now = datetime.now(UTC)
    for key, seconds in {"expected_back_by": 30, "deadline": 360, "cutoff": 960}.items():
        assert abs((horizons[key] - now).total_seconds() - seconds) < 5

    refused, payload = await runtime.try_admit(path="/api/anything")
    assert not refused
    assert payload["code"] == "runtime_restarting"
    assert payload["retryable"] is True
    assert payload["admission"] == "draining"
    assert payload["runtime_epoch"] == runtime.runtime_epoch
    assert payload["claim"] == lifecycle
    # The writer admitted before the close still counts, and releases normally.
    assert payload["runtime_in_flight"] == 1
    await runtime.release()
    assert runtime.snapshot()["runtime_in_flight"] == 0


@pytest.mark.asyncio
async def test_a_write_in_flight_at_shutdown_finishes_and_a_new_one_gets_the_typed_503(monkeypatch) -> None:
    runtime = RuntimeAdmission()
    monkeypatch.setattr(admission_module, "_RUNTIME_ADMISSION", runtime)
    started = asyncio.Event()
    finish = asyncio.Event()

    async def app(scope, receive, send):
        started.set()
        await finish.wait()
        await send({"type": "http.response.start", "status": 200, "headers": []})
        await send({"type": "http.response.body", "body": b"done"})

    middleware = RuntimeWriteAdmissionMiddleware(app)

    async def request(path: str):
        sent: list[dict] = []

        async def receive():
            return {"type": "http.request", "body": b"", "more_body": False}

        async def send(message):
            sent.append(message)

        await middleware({"type": "http", "method": "POST", "path": path, "headers": []}, receive, send)
        return sent

    in_flight = asyncio.create_task(request("/api/write"))
    await started.wait()
    runtime.begin_shutdown()
    refused = await request("/api/other-write")
    finish.set()
    completed = await in_flight

    assert refused[0]["status"] == 503
    assert json.loads(refused[1]["body"])["code"] == "runtime_restarting"
    assert completed[0]["status"] == 200 and completed[1]["body"] == b"done"
    assert runtime.snapshot()["runtime_in_flight"] == 0


@pytest.mark.asyncio
async def test_a_control_websocket_is_refused_once_admission_closes(monkeypatch) -> None:
    runtime = RuntimeAdmission()
    runtime.begin_shutdown()
    monkeypatch.setattr(admission_module, "_RUNTIME_ADMISSION", runtime)
    sent: list[dict] = []

    async def app(scope, receive, send):
        raise AssertionError("a refused upgrade must not reach the app")

    async def send(message):
        sent.append(message)

    await RuntimeWriteAdmissionMiddleware(app)(
        {"type": "websocket", "path": "/api/agents/control/ws", "extensions": {"websocket.http.response": {}}},
        None,
        send,
    )

    assert sent[0]["status"] == 503
    assert json.loads(sent[1]["body"])["code"] == "runtime_restarting"


class _Socket:
    def __init__(self, messages: list[dict] | None = None) -> None:
        self.headers = {}
        self.query_params = {}
        self.state = SimpleNamespace()
        self.scope = {}
        self.messages = list(messages or [])
        self.sent: list[dict] = []
        self.closed: tuple[int, str] | None = None

    async def accept(self) -> None:
        return None

    async def receive(self):
        if self.messages:
            return {"type": "websocket.receive", "text": json.dumps(self.messages.pop(0))}
        return {"type": "websocket.disconnect", "code": 1000}

    async def receive_json(self):
        if self.messages:
            return self.messages.pop(0)
        raise WebSocketDisconnect(code=1000)

    async def send_json(self, value: dict) -> None:
        self.sent.append(value)

    async def close(self, *, code: int = 1000, reason: str = "") -> None:
        self.closed = (code, reason)


@pytest.mark.asyncio
async def test_control_hello_sends_lifecycle_then_k3_ack(monkeypatch) -> None:
    from zerg.routers import agents_control

    runtime = RuntimeAdmission()
    registry = SimpleNamespace(
        register=AsyncMock(),
        unregister=AsyncMock(),
    )
    monkeypatch.setattr(
        agents_control,
        "get_settings",
        lambda: SimpleNamespace(testing=True, single_tenant=True, auth_disabled=True),
    )
    monkeypatch.setattr(agents_control, "get_machine_control_channel_registry", lambda: registry)
    monkeypatch.setattr(agents_control, "_resolve_agents_owner_id", lambda *_args: 7)
    monkeypatch.setattr(agents_control, "runtime_admission", lambda: runtime)
    monkeypatch.setattr(agents_control, "_reconcile_console_turns_while_connected", AsyncMock())
    websocket = _Socket([{"type": "hello", "device_id": "machine-1"}])

    await agents_control.machine_control_websocket(websocket)

    assert websocket.sent[0] == runtime.host_lifecycle()
    assert websocket.sent[1] == {"type": "hello_ack", "runtime_epoch": runtime.runtime_epoch, "admission": "open"}


@pytest.mark.asyncio
async def test_lifecycle_broadcast_bounds_stalled_send_lock() -> None:
    from zerg.services.machine_control_channel import MachineControlChannelRegistry

    websocket = _Socket()
    registry = MachineControlChannelRegistry()
    await registry.register(
        owner_id=7,
        device_id="machine-1",
        machine_name="machine-1",
        engine_build=None,
        supports=[],
        websocket=websocket,
    )
    connection = registry._connections[(7, "machine-1")]
    await connection.send_lock.acquire()
    try:
        sent = await asyncio.wait_for(
            registry.broadcast_host_lifecycle({"type": "host.lifecycle", "state": "updating"}, close_after=True),
            timeout=2.5,
        )
    finally:
        connection.send_lock.release()

    assert sent == 0
    assert websocket.sent == []
    assert websocket.closed == (1012, "host.lifecycle")


@pytest.mark.asyncio
async def test_the_shutdown_announcement_closes_control_websockets_and_ends_streams(monkeypatch) -> None:
    from zerg.services import machine_control_channel
    from zerg.services import runtime_shutdown
    from zerg.services import session_pubsub
    from zerg.services.machine_control_channel import MachineControlChannelRegistry
    from zerg.websocket.manager import topic_manager

    runtime = RuntimeAdmission()
    runtime.begin_shutdown()
    lifecycle = runtime.host_lifecycle()
    control_socket = _Socket()
    registry = MachineControlChannelRegistry()
    await registry.register(
        owner_id=7,
        device_id="machine-1",
        machine_name="machine-1",
        engine_build=None,
        supports=[],
        websocket=control_socket,
    )

    class PubSub:
        def __init__(self) -> None:
            self.events: list[tuple[str, dict]] = []

        def publish(self, topic: str, event: dict) -> None:
            self.events.append((topic, event))

    bus = PubSub()
    system_broadcast = AsyncMock()
    close_system = AsyncMock()
    monkeypatch.setattr(admission_module, "_RUNTIME_ADMISSION", runtime)
    monkeypatch.setattr(machine_control_channel, "get_machine_control_channel_registry", lambda: registry)
    monkeypatch.setattr(session_pubsub, "get_pubsub", lambda: bus)
    monkeypatch.setattr(topic_manager, "broadcast_to_topic", system_broadcast)
    monkeypatch.setattr(topic_manager, "close_all_for_host", close_system)

    await runtime_shutdown.announce_runtime_shutdown()

    assert control_socket.sent == [lifecycle]
    assert control_socket.closed == (1012, "host.lifecycle")
    assert [topic for topic, _ in bus.events] == [session_pubsub.TOPIC_TIMELINE, session_pubsub.TOPIC_HOST_LIFECYCLE]
    for _, event in bus.events:
        assert event["host_lifecycle"] == lifecycle
        assert event["drain_complete"] is True
    system_broadcast.assert_awaited_once()
    assert system_broadcast.await_args.args[1]["data"]["host_lifecycle"] == lifecycle
    close_system.assert_awaited_once()


_SERVER_SCRIPT = textwrap.dedent(
    """
    import asyncio, sys
    import uvicorn
    from starlette.applications import Starlette
    from starlette.responses import JSONResponse
    from starlette.routing import Route

    from zerg.cli.runtime_server import RuntimeServer
    from zerg.middleware.runtime_write_admission import RuntimeWriteAdmissionMiddleware
    from zerg.services.runtime_admission import runtime_admission

    def snapshot():
        return {"admission": runtime_admission().admission, "lifecycle": runtime_admission().host_lifecycle()["state"]}

    async def health(request):
        return JSONResponse(snapshot())

    async def slow_write(request):
        await asyncio.sleep(1.0)
        return JSONResponse(snapshot())

    app = Starlette(routes=[Route("/health", health), Route("/write", slow_write, methods=["POST"])])
    app.add_middleware(RuntimeWriteAdmissionMiddleware)
    RuntimeServer(uvicorn.Config(app, host="127.0.0.1", port=int(sys.argv[1]), log_level="warning", timeout_graceful_shutdown=5)).run()
    """
)


def _free_port() -> int:
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def test_sigterm_under_uvicorn_closes_admission_and_lets_the_in_flight_write_finish() -> None:
    port = _free_port()
    server = subprocess.Popen(
        [sys.executable, "-c", _SERVER_SCRIPT, str(port)],
        env={**os.environ, "PYTHONPATH": os.getcwd()},
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    base = f"http://127.0.0.1:{port}"
    try:
        deadline = time.monotonic() + 30
        while True:
            try:
                booted = httpx.get(f"{base}/health", timeout=1.0)
                break
            except httpx.TransportError:
                assert server.poll() is None, server.stdout.read().decode()
                assert time.monotonic() < deadline, "server did not start"
                time.sleep(0.1)
        assert booted.json() == {"admission": "open", "lifecycle": "serving"}

        import threading

        result: dict = {}

        def write() -> None:
            result["response"] = httpx.post(f"{base}/write", timeout=10.0)

        writer = threading.Thread(target=write)
        writer.start()
        time.sleep(0.3)  # the write is in flight
        server.send_signal(signal.SIGTERM)
        writer.join(timeout=10)
        # uvicorn re-raises the captured signal once it has shut down gracefully.
        assert server.wait(timeout=15) in (0, -signal.SIGTERM), server.stdout.read().decode()

        response = result["response"]
        assert response.status_code == 200
        # Read inside the handler after the signal: admission had already closed.
        assert response.json() == {"admission": "draining", "lifecycle": "updating"}
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()
        server.stdout.close()


@pytest.mark.asyncio
async def test_workspace_sse_emits_final_lifecycle_then_ends(monkeypatch) -> None:
    from zerg.routers import timeline
    from zerg.services import runtime_admission as admission_module
    from zerg.services.session_pubsub import TOPIC_HOST_LIFECYCLE
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test

    reset_pubsub_for_test()
    initial = {
        "type": "host.lifecycle",
        "state": "serving",
        "runtime_epoch": "runtime-test",
        "attempt_id": None,
        "phase": None,
        "expected_back_by": None,
        "deadline": None,
        "cutoff": None,
    }
    runtime = SimpleNamespace(runtime_epoch="runtime-test", admission="open", host_lifecycle=lambda: initial)
    monkeypatch.setattr(admission_module, "runtime_admission", lambda: runtime)

    class Request:
        async def is_disconnected(self) -> bool:
            return False

    async def run():
        stream = timeline._live_catalog_workspace_stream(
            Request(),
            session_id=uuid4(),
            skip_initial=False,
            last_event_id=None,
            stream_epoch=None,
        )
        connected = await anext(stream)
        host_lifecycle = await anext(stream)
        await anext(stream)  # initial workspace_changed
        waiter = asyncio.create_task(anext(stream))
        await asyncio.sleep(0)
        final = {**initial, "state": "updating", "attempt_id": "attempt-1", "phase": "drain"}
        get_pubsub().publish(
            TOPIC_HOST_LIFECYCLE,
            {"kind": "runtime_lifecycle", "host_lifecycle": final, "drain_complete": True},
        )
        final_frame = await waiter
        with pytest.raises(StopAsyncIteration):
            await anext(stream)
        return connected, host_lifecycle, final_frame, final

    connected, initial_frame, final_frame, expected_final = await run()
    connected_data = json.loads(connected["data"])
    assert connected["event"] == "connected"
    assert connected_data["runtime_epoch"] == "runtime-test"
    assert connected_data["admission"] == "open"
    assert initial_frame["event"] == "host_lifecycle"
    assert final_frame == {"event": "host_lifecycle", "data": json.dumps(expected_final)}
