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
from zerg.routers.health import catalog_reader_check
from zerg.services.catalogd_supervisor import CatalogdSupervisor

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


def test_reader_methods_are_pure_reads_including_all_projector_lane_reads():
    """Every routed method must be a pure read (never calls _run_store) and cover the projector lane."""

    projector_lane: set[str] = set()
    for method, route in CatalogDaemon._METHODS.items():
        source = _handler_source(route)
        if method in READER_METHODS:
            assert "_run_store(" not in source, f"{method} writes; it cannot be served read-only"
        if "_run_projector_read_store" not in source:
            continue
        # The raw-manifest handler serves the session page too; only its
        # projector route takes the projector-lane branch.
        if "projector: bool = False" in source and dict(route.kwargs).get("projector") is not True:
            continue
        assert "_run_store(" not in source, f"{method} writes; it cannot be served read-only"
        projector_lane.add(method)
    assert (projector_lane - _PROJECTOR_LANE_NOT_ROUTED) <= READER_METHODS
    assert _PROJECTOR_LANE_NOT_ROUTED <= projector_lane
    assert not (_PROJECTOR_LANE_NOT_ROUTED & READER_METHODS)


def test_client_routes_only_reader_methods_and_only_when_configured(root):
    plain = CatalogClient(root / "catalogd.sock")
    routed = CatalogClient(root / "catalogd.sock", reader_socket_path=root / "reader.sock")
    for method in READER_METHODS:
        assert plain.socket_path_for(method) == root / "catalogd.sock"
        assert routed.socket_path_for(method) == root / "reader.sock"
    for method in ("ping.v2", "machine.heartbeat.apply.v2", "session.timeline.list.v2", "storage.session.delete.v2"):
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
    now_iso = datetime.now(UTC).isoformat()
    dummy_hash = "0" * 64
    page = {
        "session_id": session_id,
        "generation_id": str(session.generation_id),
        "snapshot_revision": revision,
        "after_object_id": None,
        "limit": 100,
    }
    raw_manifest_params = {
        "session_id": session_id,
        "owner_id": "42",
        "after_source_key": None,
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
        "storage.session.projector.raw_manifest.v2": raw_manifest_params,
        "storage.session.raw_manifest.v2": raw_manifest_params,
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
        "auth.owner.get.v2": {},
        "auth.user.get_cp.v2": {
            "cp_user_id": 1,
            "email": "test@example.com",
            "email_verified": True,
            "display_name": "Test",
            "avatar_url": None,
        },
        "deployment.read_consistency.v2": {"observed_at": now_iso},
        "storage.source_epoch.manifest.v2": {"source_epoch": str(session.source_epoch), "after_position": None, "limit": 100},
        "storage.source_resume.read.v2": {
            "tenant_id": "tenant-1",
            "machine_id": "machine-1",
            "sources": [{"provider": "claude", "opaque_source_id": "src-1", "range_kind": "byte_offset"}],
        },
        "storage.source_epoch.precheck.v2": {
            "tenant_id": "tenant-1",
            "machine_id": "machine-1",
            "provider": "claude",
            "opaque_source_id": "src-1",
            "session_id": session_id,
            "source_epoch": str(session.source_epoch),
            "predecessor_source_epoch": None,
        },
        "storage.raw_object.exists.batch.v2": {"envelope_ids": [dummy_hash]},
        "storage.render.objects.known.batch.v2": {"object_hashes": [dummy_hash]},
        "storage.media.exists.batch.v2": {"media_hashes": [dummy_hash], "owner_id": "42"},
        "storage.media.read.v2": {"media_hash": dummy_hash, "session_id": session_id, "owner_id": "42", "limit": 10},
        "auth.device.list.v2": {"owner_id": 1, "include_revoked": False},
        "machine.enrollment.list.v2": {"owner_id": 1, "include_tokenless": False},
        "machine.presence.policy.v2": {"owner_id": 1},
        "machine.sleeps.read.v2": {"owner_id": 1, "device_id": "machine-1", "since": now_iso, "limit": 10},
        "projector.coverage.read.v2": {"projector": "search-v2"},
        "projector.state.list_lag.v2": {"projector": "search-v2", "after_session_id": None, "limit": 10},
        "session.active.list.v2": {"limit": 10, "days_back": 1, "observed_at": now_iso},
        "session.alias.resolve.v2": {"owner_id": 42, "provider_session_id": "prov-sess-1"},
        "storage.session.canary.lookup.v2": {"observed_at": now_iso, "max_age_seconds": 300},
        "storage.session.raw_neighborhood.v2": {"session_id": session_id, "owner_id": "42", "envelope_id": dummy_hash},
        "storage.session.render_manifest.v2": {
            "session_id": session_id,
            "owner_id": "42",
            "generation_id": str(session.generation_id),
            "anchor": "tail",
            "after_order_key": None,
            "before_order_key": None,
            "limit": 50,
        },
        "storage.session.turn_index.v2": {"session_id": session_id, "owner_id": "42"},
        "session.prefix.resolve.v2": {"owner_id": 42, "prefix": session_id[:8]},
        "session.provider_facts.list.v2": {"session_id": session_id},
        "session.provider_recency.list.v2": {"owner_id": 42, "days_back": 30},
        "session.provider_versions.summary.v2": {"owner_id": 42, "days_back": 30},
        "auth.device.validate.v2": {"token_hash": dummy_hash},
        "machine.health.list.v2": {
            "owner_id": 42,
            "device_id": None,
            "recent_after": None,
            "limit": 10,
            "include_tokenless": True,
        },
        "notification.presence.visible.read.v2": {"owner_id": 42, "threshold": now_iso},
        "storage.health.v2": {"owner_id": "42"},
        "storage.session.read.v2": {"session_id": session_id, "scope": "page"},
        "storage.session.timeline.list.v2": {
            "owner_id": "42",
            "before_last_activity_at": None,
            "before_session_id": None,
            "project": None,
            "provider": None,
            "include_test": False,
            "limit": 10,
        },
        "tenant.funnel.facts.read.v2": {"owner_id": "42"},
        "machine.models.list.v2": {"owner_id": 42, "device_id": "mac", "limit": 10},
        "session.input.receipt.read.v2": {
            "owner_id": 42,
            "session_id": str(session.session_id),
            "client_request_id": "nonexistent-client-req",
        },
        "session.input.recent.list.v2": {"session_id": str(session.session_id)},
        "control.grant.read.v2": {
            "session_id": str(session.session_id),
            "device_id": "mac",
            "provider": "claude",
            "capability": "send",
        },
        "machine.workspace.list.v2": {
            "owner_id": 42,
            "device_id": "mac",
            "limit": 10,
            "days_back": 30,
        },
        "session.continuation.lookup.v2": {
            "lookup": {
                "parent_session_id": str(session.session_id),
                "owner_id": 42,
                "client_request_id": "nonexistent-cont",
                "target_device_id": "mac",
                "message": "hello",
            }
        },
        "session.console.turn.starting_for_device.v2": {
            "owner_id": 42,
            "device_id": "mac",
        },
        "session.read.v2": {
            "session_id": str(session.session_id),
        },
        "session.read.batch.v2": {
            "session_ids": [str(session.session_id)],
        },
        "session.shadow_state.read.v2": {
            "session_id": str(session.session_id),
            "owner_id": 42,
        },
        "session.shadow_state.read.batch.v2": {
            "session_ids": [str(session.session_id)],
            "owner_id": 42,
        },
        "session.shadow_state.health.v2": {
            "owner_id": 42,
        },
        "session.subagents.list.v2": {
            "session_id": str(session.session_id),
            "owner_id": "42",
            "limit": 50,
        },
        "session.console.turn.current.v2": {
            "session_id": str(session.session_id),
            "owner_id": 42,
        },
        "session.input.activity.read.v2": {
            "session_id": str(session.session_id),
            "owner_id": 42,
        },
        "session.titles.search.v2": {
            "owner_id": 42,
            "query": "hello",
            "project": None,
            "provider": None,
            "environment": None,
            "device_id": None,
            "include_test": False,
            "include_automation": False,
            "days_back": 30,
            "limit": 10,
        },
        "machine.activity.summary.v2": {
            "owner_id": 42,
            "days_back": 7,
            "utc_offset_minutes": 0,
        },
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
            if "oldest_lag_seconds" in from_catalogd and "oldest_lag_seconds" in from_reader:
                c_lag = from_catalogd.pop("oldest_lag_seconds")
                r_lag = from_reader.pop("oldest_lag_seconds")
                if c_lag is not None or r_lag is not None:
                    assert c_lag is not None and r_lag is not None and abs(r_lag - c_lag) < 2.0
            assert from_reader == from_catalogd, method

        # The reader serves nothing else: not a write, not an unrouted method.
        for method, params in (
            ("storage.raw_object.commit.v2", session.commit_params()),
            ("session.timeline.list.v2", {"limit": 10, "offset": 0}),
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
