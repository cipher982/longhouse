from __future__ import annotations

import asyncio
import tempfile
import time
from pathlib import Path
from uuid import uuid4

import pytest

from zerg.catalogd.client import DEFAULT_CATALOG_RPC_TIMEOUT_SECONDS
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogRequestInvalid
from zerg.catalogd.client import CatalogRequestTooLarge
from zerg.catalogd.client import CatalogUnavailable
from zerg.catalogd.client import call_catalogd_sync
from zerg.catalogd.protocol import MAX_PAYLOAD_BYTES
from zerg.catalogd.protocol import CatalogRpcError
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.protocol import read_frame
from zerg.catalogd.protocol import write_frame


@pytest.fixture
def socket_path():
    path = Path(tempfile.gettempdir()) / f"lhc-{uuid4().hex}.sock"
    yield path
    path.unlink(missing_ok=True)


def test_default_deadline_uses_hard_failure_budget(socket_path, monkeypatch):
    monkeypatch.delenv("LONGHOUSE_TEST_CATALOG_RPC_TIMEOUT_SECONDS", raising=False)
    client = CatalogClient(socket_path)
    assert DEFAULT_CATALOG_RPC_TIMEOUT_SECONDS == 1.0
    assert client.default_timeout_seconds == 1.0


def test_test_container_widens_only_the_default_deadline(socket_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_TEST_CATALOG_RPC_TIMEOUT_SECONDS", "10")
    monkeypatch.setenv("LONGHOUSE_TEST_ISOLATED", "0")
    assert CatalogClient(socket_path).default_timeout_seconds == 1.0
    monkeypatch.setenv("LONGHOUSE_TEST_ISOLATED", "1")
    assert CatalogClient(socket_path).default_timeout_seconds == 10.0
    assert CatalogClient(socket_path, default_timeout_seconds=0.05).default_timeout_seconds == 0.05


@pytest.mark.asyncio
async def test_client_uses_call_scoped_connections_and_matches_response_ids(socket_path):
    connections = 0
    requests = 0

    async def handle(reader, writer):
        nonlocal connections, requests
        connections += 1
        try:
            while True:
                request = await read_frame(reader)
                assert isinstance(request, CatalogRpcRequest)
                requests += 1
                await write_frame(writer, CatalogRpcResponse(id=request.id, result={"method": request.method}))
        except (EOFError, asyncio.IncompleteReadError, OSError, ValueError):
            pass
        finally:
            writer.close()

    server = await asyncio.start_unix_server(handle, path=socket_path)
    client = CatalogClient(socket_path)
    try:
        assert await client.call("ping.v2") == {"method": "ping.v2"}
        assert await client.call("schema.v2") == {"method": "schema.v2"}
        assert connections == 2
        assert requests == 2
    finally:
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_concurrent_calls_do_not_wait_behind_one_socket(socket_path):
    connections = 0

    async def handle(reader, writer):
        nonlocal connections
        connections += 1
        request = await read_frame(reader)
        assert isinstance(request, CatalogRpcRequest)
        await asyncio.sleep(0.15)
        await write_frame(writer, CatalogRpcResponse(id=request.id, result={"ready": True}))
        writer.close()

    server = await asyncio.start_unix_server(handle, path=socket_path)
    client = CatalogClient(socket_path)
    started = time.monotonic()
    try:
        results = await asyncio.gather(*(client.call("ping.v2", timeout_seconds=0.5) for _ in range(5)))
        assert results == [{"ready": True}] * 5
        assert connections == 5
        assert time.monotonic() - started < 0.35
    finally:
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_admission_wait_is_part_of_call_deadline(socket_path):
    first_started = asyncio.Event()

    async def handle(reader, writer):
        request = await read_frame(reader)
        assert isinstance(request, CatalogRpcRequest)
        first_started.set()
        await asyncio.sleep(0.15)
        await write_frame(writer, CatalogRpcResponse(id=request.id, result={"ready": True}))
        writer.close()

    server = await asyncio.start_unix_server(handle, path=socket_path)
    client = CatalogClient(socket_path, max_concurrency=1)
    first = asyncio.create_task(client.call("ping.v2", timeout_seconds=0.5))
    try:
        await first_started.wait()
        started = time.monotonic()
        with pytest.raises(CatalogUnavailable, match="deadline exceeded"):
            await client.call("ping.v2", timeout_seconds=0.001)
        # Behaviour, not a stopwatch: a call that had waited for the admission
        # slot would have seen `first` complete. The old `< 0.1s` bound measured
        # the event loop's scheduling on a loaded machine, so it failed for
        # machines rather than for the change.
        assert not first.done()
        assert await first == {"ready": True}
    finally:
        if not first.done():
            first.cancel()
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_client_surfaces_typed_remote_error(socket_path):
    async def handle(reader, writer):
        request = await read_frame(reader)
        assert isinstance(request, CatalogRpcRequest)
        await write_frame(
            writer,
            CatalogRpcResponse(
                id=request.id,
                error=CatalogRpcError(
                    code="schema_incompatible",
                    message="schema mismatch",
                    retryable=False,
                    retry_after_ms=None,
                    details={"expected": 1},
                ),
            ),
        )
        writer.close()

    server = await asyncio.start_unix_server(handle, path=socket_path)
    client = CatalogClient(socket_path)
    try:
        with pytest.raises(CatalogRemoteError) as exc_info:
            await client.call("ping.v2")
        assert exc_info.value.code == "schema_incompatible"
    finally:
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_client_retries_retryable_remote_error_inside_original_deadline(socket_path):
    requests = 0

    async def handle(reader, writer):
        nonlocal requests
        request = await read_frame(reader)
        assert isinstance(request, CatalogRpcRequest)
        requests += 1
        if requests <= 3:
            response = CatalogRpcResponse(
                id=request.id,
                error=CatalogRpcError(
                    code="resource_exhausted",
                    message="catalog read lane is full",
                    retryable=True,
                    retry_after_ms=25,
                    details={},
                ),
            )
        else:
            response = CatalogRpcResponse(id=request.id, result={"ready": True})
        await write_frame(writer, response)
        writer.close()

    server = await asyncio.start_unix_server(handle, path=socket_path)
    client = CatalogClient(socket_path)
    started = time.monotonic()
    try:
        assert await client.call("ping.v2", timeout_seconds=0.5) == {"ready": True}
        assert requests == 4
        assert time.monotonic() - started >= 0.15
    finally:
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_client_maps_missing_socket_to_catalog_unavailable(socket_path):
    client = CatalogClient(socket_path, default_timeout_seconds=0.05)
    with pytest.raises(CatalogUnavailable):
        await client.call("ping.v2")


@pytest.mark.asyncio
async def test_request_larger_than_a_frame_is_too_large_not_unavailable(socket_path):
    # Nothing listens on socket_path, so a client that tried to send would say
    # CatalogUnavailable. An unframeable request is refused before any I/O and
    # never retried: resending it cannot change the outcome.
    client = CatalogClient(socket_path, default_timeout_seconds=0.5)
    oversized = {"events": [{"payload": "x" * MAX_PAYLOAD_BYTES}]}

    with pytest.raises(CatalogRequestTooLarge):
        await client.call("session.runtime.apply.v2", oversized)
    with pytest.raises(CatalogRequestTooLarge):
        call_catalogd_sync(socket_path, "session.runtime.apply.v2", params=oversized)
    # A value no frame can carry is just as permanent, and not a size problem.
    with pytest.raises(CatalogRequestInvalid) as unframeable:
        await client.call("session.runtime.apply.v2", {"events": [{"ratio": float("nan")}]})
    assert not isinstance(unframeable.value, CatalogRequestTooLarge)
    # The same call small enough to frame meets the dead socket: unavailable.
    with pytest.raises(CatalogUnavailable):
        await client.call("session.runtime.apply.v2", {"events": []})


@pytest.mark.asyncio
async def test_safe_retry_shares_one_total_deadline(socket_path):
    """Transport retries spend one budget, not one each.

    The numbers are deliberately coarse: the invariant is "elapsed stays inside
    one budget", and a 40ms budget against a 1s sleep made the distinction
    between one budget and two a scheduling artefact on any busy machine.
    """

    release = asyncio.Event()

    async def handle(_reader, writer):
        # Hold the connection until the test is done with it: a sleep long
        # enough to outlast the budget is also a sleep the teardown waits for.
        await release.wait()
        writer.close()

    server = await asyncio.start_unix_server(handle, path=socket_path)
    client = CatalogClient(socket_path, default_timeout_seconds=0.5)
    started = time.monotonic()
    try:
        with pytest.raises(CatalogUnavailable):
            await client.call("ping.v2")
        # One budget, not one per attempt: two fresh budgets would land at 2x,
        # so anything under 1.5x is one budget. Coarse numbers on purpose -- a
        # 40ms budget against a 1s sleep made the two cases scheduling noise.
        assert time.monotonic() - started < client.default_timeout_seconds * 1.5
    finally:
        release.set()
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_sync_health_client_roundtrip(socket_path):
    async def handle(reader, writer):
        request = await read_frame(reader)
        assert isinstance(request, CatalogRpcRequest)
        await write_frame(writer, CatalogRpcResponse(id=request.id, result={"ready": True}))
        writer.close()

    server = await asyncio.start_unix_server(handle, path=socket_path)
    try:
        result = await asyncio.to_thread(call_catalogd_sync, socket_path, "ping.v2")
        assert result == {"ready": True}
    finally:
        server.close()
        await server.wait_closed()


async def _counting_server(socket_path, *, close_after_response: bool = False):
    state = {"connections": 0, "requests": 0}

    async def handle(reader, writer):
        state["connections"] += 1
        try:
            while True:
                request = await read_frame(reader)
                assert isinstance(request, CatalogRpcRequest)
                state["requests"] += 1
                if request.method == "slow.v2":
                    await asyncio.sleep(0.2)
                await write_frame(writer, CatalogRpcResponse(id=request.id, result={"n": state["requests"]}))
                if close_after_response:
                    break
        except (EOFError, asyncio.IncompleteReadError, OSError, ValueError):
            pass
        finally:
            writer.close()

    server = await asyncio.start_unix_server(handle, path=socket_path)
    return server, state


@pytest.mark.asyncio
async def test_reusing_client_carries_sequential_calls_on_one_connection(socket_path):
    server, state = await _counting_server(socket_path)
    client = CatalogClient(socket_path, reuse_connections=True)
    try:
        for _ in range(5):
            await client.call("ping.v2")
        assert state == {"connections": 1, "requests": 5}
        # Concurrent calls each get their own socket; all of them are kept.
        await asyncio.gather(*(client.call("slow.v2", timeout_seconds=1.0) for _ in range(3)))
        assert state["connections"] == 3
        await asyncio.gather(*(client.call("ping.v2") for _ in range(3)))
        assert state["connections"] == 3
    finally:
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_reusing_client_drops_a_connection_its_peer_closed(socket_path):
    server, state = await _counting_server(socket_path, close_after_response=True)
    client = CatalogClient(socket_path, reuse_connections=True)
    try:
        await client.call("ping.v2")
        await asyncio.sleep(0.05)  # the peer's close reaches this side
        # Not a retry-safe method: a stale socket would surface as unavailable.
        assert await client.call("session.input.link_events.v2", {}) == {"n": 2}
        assert state["connections"] == 2
    finally:
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_reusing_client_follows_a_replaced_socket(socket_path):
    """A restarted daemon or a warm handoff replaces the socket file; old connections are not reused."""

    first, first_state = await _counting_server(socket_path)
    client = CatalogClient(socket_path, reuse_connections=True)
    second = None
    try:
        await client.call("ping.v2")
        # The successor binds a new socket at the same path while the old
        # daemon still holds its (now unreachable by path) connections.
        socket_path.unlink()
        second, second_state = await _counting_server(socket_path)
        await client.call("ping.v2")
        assert first_state["requests"] == 1
        assert second_state == {"connections": 1, "requests": 1}
    finally:
        await client.close()
        first.close()
        await first.wait_closed()
        if second is not None:
            second.close()
            await second.wait_closed()


@pytest.mark.asyncio
async def test_reusing_client_never_reuses_a_connection_whose_call_timed_out(socket_path):
    server, state = await _counting_server(socket_path)
    client = CatalogClient(socket_path, reuse_connections=True)
    try:
        with pytest.raises(CatalogUnavailable, match="deadline exceeded"):
            await client.call("slow.v2", timeout_seconds=0.05)
        # The late answer to the abandoned call must not be read as this one's.
        assert await client.call("ping.v2") == {"n": 2}
        assert state["connections"] == 2
    finally:
        await client.close()
        server.close()
        await server.wait_closed()


@pytest.mark.asyncio
async def test_reusing_client_keeps_one_idle_set_per_routed_socket(socket_path):
    """Reader-routed methods and catalogd methods never share a socket."""

    from zerg.catalogd.routing import READER_METHODS

    reader_path = socket_path.with_name(socket_path.name + ".reader")
    writer_server, writer_state = await _counting_server(socket_path)
    reader_server, reader_state = await _counting_server(reader_path)
    client = CatalogClient(socket_path, reader_socket_path=reader_path, reuse_connections=True)
    reader_method = sorted(READER_METHODS)[0]
    try:
        for _ in range(3):
            await client.call("ping.v2")
            await client.call(reader_method, {})
        assert writer_state == {"connections": 1, "requests": 3}
        assert reader_state == {"connections": 1, "requests": 3}
    finally:
        await client.close()
        for server in (writer_server, reader_server):
            server.close()
            await server.wait_closed()
        reader_path.unlink(missing_ok=True)
