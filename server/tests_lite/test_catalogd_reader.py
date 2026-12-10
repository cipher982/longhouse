"""The read-only catalog reader process (catalogd/reader.py) and its routing.

Background catalog reads moved out of catalogd's process so they stop sharing
the writer's interpreter. These tests pin that the move changes nothing a
caller can see (same answers, same method set as catalogd's projector lane),
that the reader can never write, that it fences itself when the catalog's
schema or identity changes under it, and that the supervisor runs, routes to,
restarts and stops it.
"""

from __future__ import annotations

import asyncio
import inspect
import json
import os
import shutil
import signal
import socket
import sqlite3
import sys
import uuid
from datetime import UTC
from datetime import datetime
from pathlib import Path
from uuid import uuid4

import pytest
from sqlalchemy import text
from sqlalchemy.exc import OperationalError

from tests_lite.test_search_projector_catalog_load import _Session
from zerg.catalogd.__main__ import READER_SCHEMA_FENCED_EXIT_CODE
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import encode_frame
from zerg.catalogd.reader import CatalogReaderDaemon
from zerg.catalogd.reader import CatalogReaderFenced
from zerg.catalogd.routing import READER_METHODS
from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.schema import CatalogSchemaMismatchError
from zerg.catalogd.schema import create_catalog_reader_engine
from zerg.catalogd.server import CatalogDaemon
from zerg.services.catalogd_supervisor import CatalogdSupervisor
from zerg.routers.health import catalog_reader_check

RPC_TIMEOUT_SECONDS = 10.0

# Handlers on catalogd's projector lane that are deliberately not routed (see routing.py).
_PROJECTOR_LANE_NOT_ROUTED = {"storage.session.title.dependency.health.v2"}


@pytest.fixture
def root():
    # Unix socket paths are short; pytest's tmp_path is not.
    path = Path("/tmp") / f"lhrd-{uuid4().hex[:10]}"
    path.mkdir(mode=0o700)
    yield path
    shutil.rmtree(path, ignore_errors=True)


def _handler_source(route) -> str:
    return inspect.getsource(getattr(CatalogDaemon, route.handler))


def test_reader_methods_are_exactly_catalogd_projector_lane_reads():
    """A method is routed iff its catalogd handler reads on the projector lane and never writes."""

    projector_lane: set[str] = set()
    for method, route in CatalogDaemon._METHODS.items():
        source = _handler_source(route)
        if "_run_projector_read_store" not in source:
            continue
        # The raw-manifest handler serves the session page too; only its
        # projector route takes the projector-lane branch.
        if "projector: bool = False" in source and dict(route.kwargs).get("projector") is not True:
            continue
        assert "_run_store(" not in source, f"{method} writes; it cannot be served read-only"
        projector_lane.add(method)
    assert READER_METHODS == projector_lane - _PROJECTOR_LANE_NOT_ROUTED
    assert _PROJECTOR_LANE_NOT_ROUTED <= projector_lane


def test_client_routes_only_reader_methods_and_only_when_configured(root):
    plain = CatalogClient(root / "catalogd.sock")
    routed = CatalogClient(root / "catalogd.sock", reader_socket_path=root / "reader.sock")
    for method in READER_METHODS:
        assert plain.socket_path_for(method) == root / "catalogd.sock"
        assert routed.socket_path_for(method) == root / "reader.sock"
    for method in ("ping.v2", "machine.heartbeat.apply.v2", "session.timeline.list.v2", "storage.session.raw_manifest.v2"):
        assert routed.socket_path_for(method) == root / "catalogd.sock"


def test_reader_engine_refuses_writes(root):
    database = root / "live.db"
    connection = sqlite3.connect(database)
    connection.execute("PRAGMA journal_mode=WAL")
    connection.execute("CREATE TABLE t (x INTEGER)")
    connection.commit()
    connection.close()
    engine = create_catalog_reader_engine(database)
    try:
        with engine.connect() as reader:
            assert reader.execute(text("SELECT count(*) FROM t")).scalar_one() == 0
            with pytest.raises(OperationalError, match="readonly|read-only|query_only"):
                reader.execute(text("INSERT INTO t VALUES (1)"))
    finally:
        engine.dispose()


async def _seed(catalog: CatalogClient, object_root: Path, *, objects: int) -> _Session:
    session = _Session(object_root, now=datetime.now(UTC).replace(microsecond=0))
    for _ in range(objects):
        await catalog.call("storage.raw_object.commit.v2", session.commit_params())
    return session


def _reader_calls(session: _Session, revision: int, object_ids: list[str]) -> dict[str, dict]:
    session_id = str(session.session_id)
    page = {
        "session_id": session_id,
        "generation_id": str(session.generation_id),
        "snapshot_revision": revision,
        "after_object_id": None,
        "limit": 100,
    }
    return {
        "session.input.queued.list.v2": {"limit": 10},
        "storage.session.rebuild_inputs.v2": {"session_id": session_id},
        "storage.session.rebuild_inputs.page.v2": {"session_id": session_id, "section": "raw_objects", "after": None, "limit": 2},
        "render.shadow.candidates.v2": {"limit": 10, "revision": None},
        "render.shadow.summary.v2": {},
        "storage.session.projector.read.v2": {"session_id": session_id},
        "storage.session.title.candidates.v2": {"limit": 10},
        "storage.telemetry.summary.v2": {},
        "storage.session.projector.raw_manifest.v2": {
            "session_id": session_id,
            "owner_id": "42",
            "after_source_key": None,
            "limit": 100,
        },
        "storage.session.render_objects.list.v2": page,
        "storage.session.render_objects.ids.v2": page,
        "storage.session.render_objects.read.v2": {
            "session_id": session_id,
            "generation_id": str(session.generation_id),
            "snapshot_revision": revision,
            "object_ids": object_ids,
        },
        "storage.session.purge_manifest.v2": {"session_id": session_id, "after_kind": None, "after_key": None, "limit": 100},
        "storage.session.owned.list.v2": {"owner_id": "42", "after_session_id": None, "limit": 100},
        "storage.render.unserved.health.v2": {},
        "storage.churn.health.v2": {},
    }


@pytest.mark.asyncio
async def test_reader_answers_every_routed_method_exactly_as_catalogd(root):
    catalogd = CatalogDaemon(database_path=root / "live.db", socket_path=root / "catalogd.sock")
    await catalogd.start()
    reader = CatalogReaderDaemon(database_path=root / "live.db", socket_path=root / "reader.sock")
    catalog = CatalogClient(root / "catalogd.sock", default_timeout_seconds=RPC_TIMEOUT_SECONDS)
    direct = CatalogClient(root / "reader.sock", default_timeout_seconds=RPC_TIMEOUT_SECONDS)
    try:
        await reader.start()
        session = await _seed(catalog, root / "objects-v2", objects=6)
        read = await catalog.call("storage.session.projector.read.v2", {"session_id": str(session.session_id)})
        revision = int(str(read["session"]["transcript_revision"]))
        ids = await catalog.call(
            "storage.session.render_objects.ids.v2",
            _reader_calls(session, revision, [])["storage.session.render_objects.ids.v2"],
        )
        assert len(ids["object_ids"]) == 6
        calls = _reader_calls(session, revision, ids["object_ids"][:4])
        assert set(calls) == READER_METHODS
        for method, params in calls.items():
            from_catalogd = await catalog.call(method, params)
            from_reader = await direct.call(method, params)
            # A read stamps the clock it read at; everything else is the data.
            from_catalogd.pop("observed_at", None)
            from_reader.pop("observed_at", None)
            assert from_reader == from_catalogd, method

        # The reader serves nothing else: not a write, not an interactive read.
        for method, params in (
            ("storage.raw_object.commit.v2", session.commit_params()),
            ("session.read.v2", {"session_id": str(session.session_id)}),
        ):
            with pytest.raises(CatalogRemoteError) as refused:
                await direct.call(method, params)
            assert refused.value.code == "unknown_method"
        ping = await direct.call("ping.v2")
        assert ping["role"] == "reader" and ping["schema_version"] == CATALOG_SCHEMA_VERSION
    finally:
        await reader.close()
        await catalogd.close()
    assert not (root / "reader.sock").exists()


def _set_schema_version(database: Path, version: int) -> None:
    connection = sqlite3.connect(database)
    try:
        connection.execute(f"PRAGMA user_version={version}")
        connection.execute("UPDATE catalog_meta SET schema_version = ?", (version,))
        connection.commit()
    finally:
        connection.close()


@pytest.mark.asyncio
async def test_reader_fences_itself_when_a_newer_catalogd_migrates(root):
    database = root / "live.db"
    catalogd = CatalogDaemon(database_path=database, socket_path=root / "catalogd.sock")
    await catalogd.start()
    await catalogd.close()
    reader = CatalogReaderDaemon(database_path=database, socket_path=root / "reader.sock", fence_interval_seconds=0.05)
    client = CatalogClient(root / "reader.sock", default_timeout_seconds=RPC_TIMEOUT_SECONDS)
    await reader.start()
    try:
        assert (await client.call("ping.v2"))["ready"] is True
        _set_schema_version(database, CATALOG_SCHEMA_VERSION + 1)

        async def fenced_reason():
            return reader.fenced

        assert "schema" in await _eventually(fenced_reason, timeout=5.0)
        # A request that reaches the reader before it exits is refused. The refusal
        # is retryable, so the client retries it until its deadline: a short one
        # keeps the test from waiting out the 10 s default twice.
        for method, params in (("ping.v2", {}), ("storage.session.owned.list.v2", _OWNED_LIST)):
            with pytest.raises(CatalogRemoteError) as refused:
                await client.call(method, params, timeout_seconds=1.0)
            assert refused.value.code == "schema_incompatible"
        # And the process's serve loop ends, so the process exits.
        with pytest.raises(CatalogReaderFenced, match="schema"):
            await asyncio.wait_for(reader.serve_forever(), timeout=5.0)
    finally:
        await reader.close()

    # A restart against the schema it was not built for stops at startup.
    with pytest.raises(CatalogSchemaMismatchError):
        await CatalogReaderDaemon(database_path=database, socket_path=root / "reader.sock").start()
    assert not (root / "reader.sock").exists()


@pytest.mark.asyncio
async def test_a_fenced_reader_process_exits_even_while_a_client_stalls_a_connection(root):
    """A fenced reader logged its fence and never exited (CI, 2026-12-04): its exit
    waited on connections. It holds no writes, so it must exit at the fence
    whatever its clients do; here one pipelines pings and never reads the answers,
    which parks that connection's handler on a full socket."""

    database = root / "live.db"
    catalogd = CatalogDaemon(database_path=database, socket_path=root / "catalogd.sock")
    await catalogd.start()
    await catalogd.close()
    reader_socket = root / "reader.sock"
    process = await asyncio.create_subprocess_exec(
        sys.executable, "-m", "zerg.catalogd", "--reader", "--database", str(database), "--socket", str(reader_socket)
    )
    stalled = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        client = CatalogClient(reader_socket, default_timeout_seconds=RPC_TIMEOUT_SECONDS)

        async def answering():
            try:
                return (await client.call("ping.v2", timeout_seconds=1.0))["ready"]
            except (CatalogUnavailable, CatalogRemoteError):
                return None

        assert await _eventually(answering)
        await client.close()

        stalled.connect(str(reader_socket))
        stalled.setblocking(False)
        ping = encode_frame(CatalogRpcRequest(id=uuid4().hex, method="ping.v2", deadline_mono_ns=str(2**62), params={}))
        # Send until the reader stops taking requests: its answers have filled
        # the socket this client never reads, and that handler waits on it.
        sent = 0
        blocked_polls = 0
        loop = asyncio.get_running_loop()
        give_up = loop.time() + 20.0
        while blocked_polls < 25 and loop.time() < give_up:
            try:
                sent += stalled.send(ping)
                blocked_polls = 0
            except BlockingIOError:
                blocked_polls += 1
                await asyncio.sleep(0.02)
        assert blocked_polls >= 25 and sent > 200_000, f"the reader kept reading ({sent} bytes sent)"

        connection = sqlite3.connect(database)
        connection.execute("UPDATE catalog_meta SET catalog_id = ?", (str(uuid.uuid4()),))
        connection.commit()
        connection.close()

        assert await asyncio.wait_for(process.wait(), timeout=10.0) == READER_SCHEMA_FENCED_EXIT_CODE
    finally:
        stalled.close()
        if process.returncode is None:
            process.kill()
            await process.wait()


@pytest.mark.asyncio
async def test_reader_never_creates_a_catalog(root):
    with pytest.raises(Exception, match="does not exist"):
        await CatalogReaderDaemon(database_path=root / "live.db", socket_path=root / "reader.sock").start()
    assert not (root / "live.db").exists()


async def _ping_or_none(client: CatalogClient) -> dict | None:
    try:
        return await client.call("ping.v2", timeout_seconds=1.0)
    except (CatalogUnavailable, CatalogRemoteError):
        return None


@pytest.mark.asyncio
async def test_a_gated_reader_opens_the_catalog_only_on_its_start_line(root):
    """A warm candidate's reader boots before the permit and must not touch the
    catalog or the socket path until its supervisor lets it; end of input ends it."""

    database = root / "live.db"
    catalogd = CatalogDaemon(database_path=database, socket_path=root / "catalogd.sock")
    await catalogd.start()
    await catalogd.close()
    reader_socket = root / "reader.sock"
    command = [
        sys.executable,
        "-m",
        "zerg.catalogd",
        "--reader",
        "--wait-for-start",
        "--database",
        str(database),
        "--socket",
        str(reader_socket),
    ]

    abandoned = await asyncio.create_subprocess_exec(*command, stdin=asyncio.subprocess.PIPE)
    try:
        abandoned.stdin.close()
        assert await asyncio.wait_for(abandoned.wait(), timeout=30) == 0
        assert not reader_socket.exists()
    finally:
        if abandoned.returncode is None:
            abandoned.kill()
            await abandoned.wait()

    gated = await asyncio.create_subprocess_exec(*command, stdin=asyncio.subprocess.PIPE)
    client = CatalogClient(reader_socket, default_timeout_seconds=RPC_TIMEOUT_SECONDS)
    try:
        await asyncio.sleep(1.0)
        assert gated.returncode is None
        assert not reader_socket.exists(), "a gated reader publishes nothing before its start line"
        gated.stdin.write(b"start\n")
        await gated.stdin.drain()
        gated.stdin.close()
        ping = await _eventually(lambda: _ping_or_none(client))
        assert ping["role"] == "reader" and ping["pid"] == gated.pid
    finally:
        await client.close()
        if gated.returncode is None:
            gated.terminate()
            await gated.wait()


def _warm_candidate_env(monkeypatch, handoff_dir: Path) -> None:
    from datetime import timedelta

    from zerg.services import catalog_handoff as handoff_module

    handoff_dir.mkdir()
    monkeypatch.setenv("LONGHOUSE_CATALOG_HANDOFF_DIR", str(handoff_dir))
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_PENDING", "1")
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_ATTEMPT_ID", "a-warm")
    monkeypatch.setenv("LONGHOUSE_CLAIM_CUTOFF", (datetime.now(UTC) + timedelta(seconds=120)).isoformat())
    handoff_module.reset_catalog_handoff_for_tests(None)


@pytest.mark.asyncio
async def test_warm_supervisor_boots_its_reader_before_the_permit_and_never_adopts_the_predecessors(root, monkeypatch):
    """On david010 the reader booted only after catalogd answered: 1.2-2.4 s of
    every cutover's closed-writes window. A warm candidate now spawns it with
    catalogd, and that same process opens the catalog once this candidate's
    catalogd is up, never sharing the socket with the predecessor's reader."""

    from zerg.runtime_boot import RUNTIME_BOOT_ID
    from zerg.services import catalog_handoff as handoff_module

    database = root / "live.db"
    reader_socket = root / "reader.sock"
    predecessor = CatalogDaemon(database_path=database, socket_path=root / "catalogd.sock")
    await predecessor.start()
    predecessor_reader = CatalogReaderDaemon(database_path=database, socket_path=reader_socket)
    await predecessor_reader.start()
    _warm_candidate_env(monkeypatch, root / "handoff")
    supervisor = CatalogdSupervisor(database_path=database, socket_path=root / "catalogd.sock", handoff=True)
    reader_client = CatalogClient(reader_socket, default_timeout_seconds=RPC_TIMEOUT_SECONDS)
    start = asyncio.create_task(supervisor.start(readiness_timeout_seconds=60))
    try:

        async def spawned():
            return supervisor._reader_process

        warm_reader = await _eventually(spawned)
        await asyncio.sleep(1.0)
        assert warm_reader.returncode is None and not start.done()
        assert (await reader_client.call("ping.v2"))["pid"] == os.getpid(), "the predecessor's reader still serves"
        assert supervisor._reader_process is warm_reader, "the predecessor's reader is never adopted"

        (root / "handoff" / "a-warm.permit").write_text(json.dumps({"attempt_id": "a-warm"}))
        # A drained predecessor stops its reader, then releases the catalog.
        await predecessor_reader.close()
        await predecessor.close()
        ping = await asyncio.wait_for(start, timeout=60)
        assert ping["runtime_boot_id"] == RUNTIME_BOOT_ID

        async def ours():
            current = await _ping_or_none(reader_client)
            return current if current and current.get("runtime_boot_id") == RUNTIME_BOOT_ID else None

        assert (await _eventually(ours))["pid"] == warm_reader.pid, "the reader spawned before the permit is the one that serves"
    finally:
        if not start.done():
            start.cancel()
            await asyncio.gather(start, return_exceptions=True)
        await reader_client.close()
        await supervisor.stop()
        await predecessor_reader.close()
        await predecessor.close()
        handoff_module.reset_catalog_handoff_for_tests(None)


@pytest.mark.asyncio
async def test_stopping_a_warm_candidate_ends_its_gated_reader_at_once(root, monkeypatch):
    from zerg.services import catalog_handoff as handoff_module

    database = root / "live.db"
    catalogd = CatalogDaemon(database_path=database, socket_path=root / "catalogd.sock")
    await catalogd.start()
    await catalogd.close()
    _warm_candidate_env(monkeypatch, root / "handoff")
    supervisor = CatalogdSupervisor(database_path=database, socket_path=root / "catalogd.sock", handoff=True)
    start = asyncio.create_task(supervisor.start(readiness_timeout_seconds=60))
    try:

        async def spawned():
            return supervisor._reader_process

        warm_reader = await _eventually(spawned)
        stopping = asyncio.create_task(supervisor.stop())
        # Inside the SIGKILL grace: the closed stdin, not the kill timer, ends it.
        await asyncio.wait_for(warm_reader.wait(), timeout=4.0)
        await stopping
        assert not (root / "reader.sock").exists()
    finally:
        start.cancel()
        await asyncio.gather(start, return_exceptions=True)
        await supervisor.stop()
        handoff_module.reset_catalog_handoff_for_tests(None)


async def _eventually(predicate, timeout: float = 15.0):
    deadline = asyncio.get_running_loop().time() + timeout
    while True:
        value = await predicate()
        if value:
            return value
        if asyncio.get_running_loop().time() >= deadline:
            raise AssertionError("condition did not hold in time")
        await asyncio.sleep(0.05)


def _status(path: Path) -> dict:
    try:
        return json.loads(path.read_text())
    except (FileNotFoundError, json.JSONDecodeError):
        return {}


_OWNED_LIST = {"owner_id": "42", "after_session_id": None, "limit": 10}


@pytest.mark.asyncio
async def test_supervisor_runs_routes_to_restarts_and_stops_the_reader(root):
    supervisor = CatalogdSupervisor(database_path=root / "live.db", socket_path=root / "catalogd.sock")
    await supervisor.start()
    try:
        status = _status(supervisor.reader_status_path)
        assert status["status"] == "running" and status["ownership"] == "owned"
        first_reader = supervisor._reader_process
        assert first_reader is not None and status["ping"]["pid"] == first_reader.pid
        assert (await supervisor.client.call("storage.session.owned.list.v2", _OWNED_LIST))["sessions"] == []
        # /api/health grades the reader: pass for a reader, warn for catalogd
        # answering on the wrong socket and for no reader at all.
        assert (await asyncio.to_thread(catalog_reader_check, supervisor.reader_socket_path))["status"] == "pass"
        assert (await asyncio.to_thread(catalog_reader_check, supervisor.socket_path))["status"] == "warn"

        # Routing is real: with the reader gone a routed read fails while
        # catalogd keeps answering everything else.
        first_reader.kill()
        await first_reader.wait()
        assert (await asyncio.to_thread(catalog_reader_check, supervisor.reader_socket_path))["status"] == "warn"
        with pytest.raises(CatalogUnavailable):
            await supervisor.client.call("storage.session.owned.list.v2", _OWNED_LIST, timeout_seconds=0.05)
        assert (await supervisor.client.call("ping.v2"))["ready"] is True

        async def restarted():
            current = _status(supervisor.reader_status_path)
            ping = current.get("ping") or {}
            return current if current.get("status") == "running" and ping.get("pid") not in (None, first_reader.pid) else None

        status = await _eventually(restarted)
        assert status["restart_count"] == 1
        assert (await supervisor.projector_client.call("storage.session.owned.list.v2", _OWNED_LIST))["sessions"] == []

        # The catalog's identity changing under the reader fences it; it
        # exits and the supervisor brings up one that matches the file.
        connection = sqlite3.connect(root / "live.db")
        connection.execute("UPDATE catalog_meta SET catalog_id = ?", (str(uuid.uuid4()),))
        connection.commit()
        connection.close()
        second_pid = status["ping"]["pid"]

        async def refenced():
            current = _status(supervisor.reader_status_path)
            ping = current.get("ping") or {}
            return current if current.get("status") == "running" and ping.get("pid") not in (None, second_pid) else None

        status = await _eventually(refenced)
        assert status["restart_count"] == 2
    finally:
        reader = supervisor._reader_process
        await supervisor.stop()
    assert reader is None or reader.returncode is not None
    assert _status(supervisor.reader_status_path)["status"] == "stopped"
    assert not supervisor.reader_socket_path.exists()
    assert not (root / "catalogd.sock").exists()


@pytest.mark.asyncio
async def test_supervisor_replaces_a_reader_that_stops_answering_without_exiting(root, monkeypatch):
    """A fenced reader once logged its stop and never exited (CI, 2026-11-29); nothing replaced it."""

    import zerg.services.catalogd_supervisor as supervisor_module

    # The production windows are 3 s unusable, then 5 s for SIGTERM (which a
    # stopped reader cannot act on); the contract is the same at a fraction.
    monkeypatch.setattr(supervisor_module, "CATALOG_READER_UNUSABLE_KILL_SECONDS", 1.0)
    monkeypatch.setattr(supervisor_module, "CATALOG_READER_TERMINATE_GRACE_SECONDS", 0.5)
    supervisor = CatalogdSupervisor(database_path=root / "live.db", socket_path=root / "catalogd.sock")
    # The test container widens every client deadline to absorb a loaded host;
    # the health ping to a stopped reader would wait all of it each time.
    supervisor.reader_health_client.default_timeout_seconds = 2.0
    await supervisor.start()
    hung = supervisor._reader_process
    assert hung is not None
    try:
        os.kill(hung.pid, signal.SIGSTOP)  # alive, holding its socket, answering nothing

        async def replaced():
            current = _status(supervisor.reader_status_path)
            ping = current.get("ping") or {}
            return current if current.get("status") == "running" and ping.get("pid") not in (None, hung.pid) else None

        status = await _eventually(replaced, timeout=30.0)
        assert status["restart_count"] == 1
        assert hung.returncode is not None
        assert (await supervisor.projector_client.call("storage.session.owned.list.v2", _OWNED_LIST))["sessions"] == []
    finally:
        if hung.returncode is None:
            hung.kill()
            await hung.wait()
        await supervisor.stop()
