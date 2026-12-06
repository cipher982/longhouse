from __future__ import annotations

import asyncio
import json
import logging
import os
import subprocess
import sys
from pathlib import Path
from uuid import uuid4

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from zerg.catalogd.client import CatalogClient
from zerg.services import catalogd_supervisor as catalogd_supervisor_module
from zerg.services.catalogd_supervisor import CATALOGD_COLD_START_READINESS_TIMEOUT_SECONDS
from zerg.services.catalogd_supervisor import CATALOGD_PROJECTOR_RPC_TIMEOUT_SECONDS
from zerg.services.catalogd_supervisor import CatalogdSupervisor


@pytest.fixture
def supervisor_paths():
    root = Path("/tmp") / f"lhcds-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _external_catalogd(database_path: Path, socket_path: Path, *, schema_generation: str | None = None):
    if schema_generation is None:
        command = [
            sys.executable,
            "-m",
            "zerg.catalogd",
            "--database",
            str(database_path),
            "--socket",
            str(socket_path),
        ]
    else:
        command = [
            sys.executable,
            "-c",
            (
                "import asyncio,sys; from pathlib import Path; "
                "from zerg.catalogd.server import CatalogDaemon; "
                "d=CatalogDaemon(database_path=Path(sys.argv[1]),socket_path=Path(sys.argv[2]),"
                "schema_generation=sys.argv[3]); "
                "exec('async def run():\\n await d.start()\\n await d.serve_forever()'); "
                "asyncio.run(run())"
            ),
            str(database_path),
            str(socket_path),
            schema_generation,
        ]
    return subprocess.Popen(
        command,
        cwd=Path(__file__).parents[1],
        env=os.environ.copy(),
    )


async def _terminate_and_wait(process: subprocess.Popen, timeout: float = 10.0) -> None:
    """Stop an external catalogd without blocking this test's event loop.

    catalogd's shutdown waits for every open connection to close (asyncio
    Server.wait_closed). A supervisor ping in flight on this loop is one of
    them, so a synchronous Popen.wait() here deadlocks the two until it times out.

    The deadline is a budget, not the assertion. On a loaded two-vCPU runner the
    graceful window can expire while the process is still closing, and these
    tests only require that the predecessor is gone before the successor opens,
    not that it was polite about it: escalate to SIGKILL rather than failing the
    job on the wait.
    """
    process.terminate()
    try:
        await asyncio.to_thread(process.wait, timeout)
    except subprocess.TimeoutExpired:
        process.kill()
        await asyncio.to_thread(process.wait, timeout)


async def _eventually_new_ping(client: CatalogClient, old_pid: int, timeout: float = 10.0):
    deadline = asyncio.get_running_loop().time() + timeout
    while asyncio.get_running_loop().time() < deadline:
        try:
            ping = await client.call("ping.v2")
            if ping["pid"] != old_pid:
                return ping
        except Exception:
            pass
        await asyncio.sleep(0.05)
    raise AssertionError("catalogd supervisor did not replace the dead process")


async def _eventually_running_status(path: Path, expected_pid: int, timeout: float = 10.0):
    deadline = asyncio.get_running_loop().time() + timeout
    while asyncio.get_running_loop().time() < deadline:
        try:
            payload = json.loads(path.read_text())
            if payload.get("status") == "running" and payload.get("ping", {}).get("pid") == expected_pid:
                return payload
        except (FileNotFoundError, json.JSONDecodeError):
            pass
        await asyncio.sleep(0.05)
    raise AssertionError("catalogd supervisor status did not converge to running")


@pytest.mark.asyncio
async def test_runtime_wrapper_grants_catalogd_the_container_cold_start_budget(monkeypatch):
    observed: list[float] = []

    class Supervisor:
        async def start(self, *, readiness_timeout_seconds: float):
            observed.append(readiness_timeout_seconds)
            return {"ready": True}

    monkeypatch.setattr(catalogd_supervisor_module, "_supervisor", Supervisor())

    assert await catalogd_supervisor_module.start_catalogd_supervisor() == {"ready": True}
    assert observed == [CATALOGD_COLD_START_READINESS_TIMEOUT_SECONDS]
    assert CATALOGD_COLD_START_READINESS_TIMEOUT_SECONDS == 90.0


def test_supervisor_keeps_interactive_and_projector_deadlines_separate(supervisor_paths, monkeypatch):
    monkeypatch.delenv("LONGHOUSE_TEST_CATALOG_RPC_TIMEOUT_SECONDS", raising=False)  # asserts the production default
    database_path, socket_path = supervisor_paths
    supervisor = CatalogdSupervisor(database_path=database_path, socket_path=socket_path)

    assert supervisor.client.default_timeout_seconds == 1.0
    assert supervisor.projector_client.default_timeout_seconds == CATALOGD_PROJECTOR_RPC_TIMEOUT_SECONDS
    assert CATALOGD_PROJECTOR_RPC_TIMEOUT_SECONDS == 15.0


@pytest.mark.asyncio
async def test_supervisor_owns_restarts_and_stops_child(supervisor_paths):
    database_path, socket_path = supervisor_paths
    supervisor = CatalogdSupervisor(database_path=database_path, socket_path=socket_path)
    first = await supervisor.start()
    assert supervisor.ownership == "owned"
    assert supervisor._process is not None
    supervisor._process.kill()
    replacement = await _eventually_new_ping(supervisor.client, first["pid"])
    assert replacement["catalog_id"] == first["catalog_id"]
    status = await _eventually_running_status(supervisor.status_path, replacement["pid"])
    assert status["restart_count"] == 1
    await supervisor.stop()
    assert not socket_path.exists()


def test_status_logs_only_meaningful_transitions(supervisor_paths, caplog):
    database_path, socket_path = supervisor_paths
    supervisor = CatalogdSupervisor(database_path=database_path, socket_path=socket_path)

    with caplog.at_level(logging.INFO, logger="zerg.services.catalogd_supervisor"):
        supervisor._write_status("starting", ownership="owned", pid=123)
        supervisor._write_status("starting", ownership="owned", pid=123)
        supervisor._write_status("degraded", log_transition=False, ownership="owned", error="transient ping")
        supervisor._write_status("running", ownership="owned", restart_count=0)

    transitions = [record for record in caplog.records if getattr(record, "event", None) == "supervisor_state_changed"]
    assert [record.status for record in transitions] == ["starting", "running"]
    assert transitions[0].tag == "CATALOGD"
    assert transitions[0].pid == 123
    assert not hasattr(transitions[0], "ping")


@pytest.mark.asyncio
async def test_supervisor_adopts_compatible_existing_daemon_without_killing_it(supervisor_paths):
    database_path, socket_path = supervisor_paths
    external = _external_catalogd(database_path, socket_path)
    probe = CatalogClient(socket_path)
    try:
        deadline = asyncio.get_running_loop().time() + 10
        while True:
            try:
                external_ping = await probe.call("ping.v2")
                break
            except Exception:
                if asyncio.get_running_loop().time() >= deadline:
                    raise
                await asyncio.sleep(0.05)
        supervisor = CatalogdSupervisor(database_path=database_path, socket_path=socket_path)
        adopted_ping = await supervisor.start()
        assert adopted_ping["pid"] == external_ping["pid"]
        assert supervisor.ownership == "adopted"
        await supervisor.stop()
        assert external.poll() is None
        assert (await probe.call("ping.v2"))["pid"] == external.pid
    finally:
        await probe.close()
        if external.poll() is None:
            await _terminate_and_wait(external)


@pytest.mark.asyncio
async def test_supervisor_waits_for_incompatible_owner_then_takes_over(supervisor_paths):
    database_path, socket_path = supervisor_paths
    external = _external_catalogd(database_path, socket_path, schema_generation="old-generation")
    probe = CatalogClient(socket_path)
    supervisor = CatalogdSupervisor(database_path=database_path, socket_path=socket_path)
    start_task = None
    try:
        deadline = asyncio.get_running_loop().time() + 5
        while True:
            try:
                old_ping = await probe.call("ping.v2")
                if old_ping["schema_generation"] == "old-generation":
                    break
            except Exception:
                pass
            if asyncio.get_running_loop().time() >= deadline:
                raise AssertionError("incompatible catalogd never became visible")
            await asyncio.sleep(0.05)
        start_task = asyncio.create_task(supervisor.start(readiness_timeout_seconds=10))
        await asyncio.sleep(0.15)
        assert not start_task.done()
        assert external.poll() is None

        await _terminate_and_wait(external)
        replacement = await start_task
        assert replacement["pid"] != old_ping["pid"]
        assert supervisor.ownership == "owned"
    finally:
        await probe.close()
        if external.poll() is None:
            await _terminate_and_wait(external)
        if start_task is not None and not start_task.done():
            start_task.cancel()
        await supervisor.stop()


@pytest.mark.asyncio
async def test_api_readiness_survives_catalogd_kill_and_recovers(supervisor_paths, monkeypatch):
    from types import SimpleNamespace

    from zerg.catalogd.schema import CATALOG_SCHEMA_GENERATION
    from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
    from zerg.database import make_engine
    from zerg.routers import health as health_router

    database_path, socket_path = supervisor_paths
    supervisor = CatalogdSupervisor(database_path=database_path, socket_path=socket_path)
    first = await supervisor.start()
    engine = make_engine(f"sqlite:///{database_path}")

    import zerg.database as database_module

    monkeypatch.setattr(health_router, "get_settings", lambda: SimpleNamespace(testing=False))
    monkeypatch.setattr(database_module, "default_engine", engine)
    monkeypatch.setattr(database_module, "get_live_engine", lambda: engine)
    monkeypatch.setattr(database_module, "live_store_configured", lambda: True)
    monkeypatch.setattr(database_module, "get_wal_bytes", lambda: 0)
    monkeypatch.setattr(
        "zerg.services.catalogd_supervisor.catalogd_paths",
        lambda: (database_path, socket_path),
    )
    monkeypatch.setattr(health_router, "_write_serializer_stall_check", lambda: (False, {}))
    monkeypatch.setattr(health_router, "_live_write_serializer_check", lambda: (False, {}))
    app = FastAPI()
    app.get("/readyz")(health_router.readyz_check)
    client = TestClient(app)
    try:
        healthy = client.get("/readyz")
        assert healthy.status_code == 200
        assert healthy.json() == {"status": "ok"}

        assert supervisor._process is not None
        supervisor._process.kill()
        await supervisor._process.wait()
        unavailable = client.get("/readyz")
        assert unavailable.status_code == 503
        assert unavailable.json()["reason"] == "catalog_unavailable"

        replacement = await _eventually_new_ping(supervisor.client, first["pid"])
        assert replacement["schema_version"] == CATALOG_SCHEMA_VERSION
        assert replacement["schema_generation"] == CATALOG_SCHEMA_GENERATION
        recovered = client.get("/readyz")
        assert recovered.status_code == 200
    finally:
        client.close()
        await supervisor.stop()
        engine.dispose()


def test_catalogd_paths_falls_back_to_short_private_runtime_dir(tmp_path, monkeypatch):
    from types import SimpleNamespace

    from zerg.services import catalogd_supervisor as supervisor_module

    database_path = tmp_path / ("deep" * 30) / "longhouse-live.db"
    monkeypatch.setattr(
        supervisor_module,
        "get_settings_unchecked",
        lambda: SimpleNamespace(live_database_url=f"sqlite:///{database_path}"),
    )

    selected_database, socket_path = supervisor_module.catalogd_paths()

    assert selected_database == database_path
    assert len(os.fsencode(socket_path.with_name(f".{socket_path.name}.tmp.{os.getpid()}"))) < 104
    assert socket_path.parent.stat().st_mode & 0o077 == 0


@pytest.mark.asyncio
async def test_handoff_supervisor_never_adopts_the_predecessor_and_opens_only_after_it_exits(supervisor_paths, tmp_path, monkeypatch):
    """B2 warm candidate: one catalog writer, the predecessor's, until it exits."""
    import json as _json
    from datetime import datetime
    from datetime import timedelta
    from datetime import timezone

    from zerg.runtime_boot import RUNTIME_BOOT_ID
    from zerg.services import catalog_handoff as handoff_module

    database_path, socket_path = supervisor_paths
    predecessor = _external_catalogd(database_path, socket_path)
    client = CatalogClient(socket_path)
    handoff_dir = tmp_path / "handoff"
    handoff_dir.mkdir()
    monkeypatch.setenv("LONGHOUSE_CATALOG_HANDOFF_DIR", str(handoff_dir))
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_PENDING", "1")
    monkeypatch.setenv("LONGHOUSE_DEPLOYMENT_ATTEMPT_ID", "a-warm")
    monkeypatch.setenv("LONGHOUSE_CLAIM_CUTOFF", (datetime.now(timezone.utc) + timedelta(seconds=60)).isoformat())
    handoff_module.reset_catalog_handoff_for_tests(None)
    supervisor = CatalogdSupervisor(database_path=database_path, socket_path=socket_path, handoff=True)

    async def no_reader():
        # The handoff is the writer's; the read-only sibling has its own tests.
        return None

    monkeypatch.setattr(supervisor, "_start_reader", no_reader)
    try:
        predecessor_pid = (await _eventually_new_ping(client, -1))["pid"]
        start = asyncio.create_task(supervisor.start(readiness_timeout_seconds=30))
        await asyncio.sleep(0.5)
        assert not start.done(), "the predecessor's catalogd on the shared socket is not adopted"

        (handoff_dir / "a-warm.permit").write_text(_json.dumps({"attempt_id": "a-warm"}))
        await asyncio.sleep(0.5)
        assert not start.done(), "the permit alone does not open a catalog the predecessor holds"
        assert (await client.call("ping.v2"))["pid"] == predecessor_pid

        await _terminate_and_wait(predecessor)
        ping = await asyncio.wait_for(start, timeout=20)
        assert ping["runtime_boot_id"] == RUNTIME_BOOT_ID
        assert supervisor.ownership == "owned"
    finally:
        await supervisor.stop()
        await client.close()
        if predecessor.poll() is None:
            await _terminate_and_wait(predecessor)
        handoff_module.reset_catalog_handoff_for_tests(None)


def test_external_catalogd_socket_env_gives_a_fresh_client_per_call(monkeypatch, tmp_path):
    from zerg.services import catalogd_supervisor

    monkeypatch.setattr(catalogd_supervisor, "_supervisor", None)
    monkeypatch.delenv(catalogd_supervisor.CATALOGD_EXTERNAL_SOCKET_ENV, raising=False)
    assert catalogd_supervisor.get_catalogd_client() is None
    assert catalogd_supervisor.get_catalogd_projector_client() is None

    socket_path = tmp_path / "external.sock"
    monkeypatch.setenv(catalogd_supervisor.CATALOGD_EXTERNAL_SOCKET_ENV, str(socket_path))
    first = catalogd_supervisor.get_catalogd_client()
    second = catalogd_supervisor.get_catalogd_client()
    assert first is not None and second is not None and first is not second
    assert first.socket_path == socket_path
    assert catalogd_supervisor.get_catalogd_projector_client() is not None


@pytest.mark.asyncio
async def test_catalogd_supervisor_inprocess_mode_runs_without_subprocesses(supervisor_paths):
    database_path, socket_path = supervisor_paths
    supervisor = CatalogdSupervisor(
        database_path=database_path,
        socket_path=socket_path,
        inprocess=True,
        reader_enabled=False,
    )
    try:
        ping = await supervisor.start(readiness_timeout_seconds=10)
        assert ping["ready"] is True
        assert ping["pid"] == os.getpid()
        assert supervisor.ownership == "owned"
        assert supervisor._process is None
        assert supervisor._reader_process is None
        assert supervisor.reader_socket_path is None
        assert supervisor._inprocess_thread is not None and supervisor._inprocess_thread.is_alive()

        # Both async and sync callers work without deadlocking the event loop
        from zerg.catalogd.client import call_catalogd_sync

        sync_ping = call_catalogd_sync(socket_path, "ping.v2", timeout_seconds=2.0)
        assert sync_ping["pid"] == os.getpid()

        # A reader-lane RPC routes straight through catalogd's own socket
        sessions = await supervisor.projector_client.call("storage.session.title.candidates.v2", {"limit": 5})
        assert isinstance(sessions, dict)
    finally:
        await supervisor.stop()
        assert supervisor._inprocess_thread is None
        assert not socket_path.exists()
