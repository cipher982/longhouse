from __future__ import annotations

import asyncio
import json
import logging
import os
import sys
from pathlib import Path
from uuid import uuid4

import pytest

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogUnavailable
from zerg.searchd.store import SCHEMA_GENERATION
from zerg.searchd.store import SCHEMA_VERSION
from zerg.services.searchd_supervisor import SearchdSupervisor


@pytest.fixture
def supervisor_paths():
    root = Path("/tmp") / f"lhsds-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    yield root / "search.db", root / "searchd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


async def _eventually_restarted(client: CatalogClient, old_pid: int, timeout: float = 10.0):
    deadline = asyncio.get_running_loop().time() + timeout
    while asyncio.get_running_loop().time() < deadline:
        try:
            ping = await client.call("search.ping.v2")
            if ping["pid"] != old_pid:
                return ping
        except Exception:
            pass
        await asyncio.sleep(0.05)
    raise AssertionError("searchd supervisor did not replace the dead process")


@pytest.mark.asyncio
async def test_searchd_supervisor_owns_restarts_and_stops_child(supervisor_paths):
    database_path, socket_path = supervisor_paths
    supervisor = SearchdSupervisor(database_path=database_path, socket_path=socket_path)
    first = await supervisor.start(readiness_timeout_seconds=10)
    assert first is not None
    assert first["schema_version"] == SCHEMA_VERSION
    assert first["schema_generation"] == SCHEMA_GENERATION
    assert supervisor.ownership == "owned"
    assert supervisor._process is not None

    supervisor._process.kill()
    replacement = await _eventually_restarted(supervisor.client, first["pid"])
    assert replacement["pid"] != first["pid"]
    assert supervisor._restart_count == 1

    await supervisor.stop()
    assert supervisor._process is None
    assert supervisor._task is None
    assert not socket_path.exists()


def test_status_logs_only_meaningful_transitions(supervisor_paths, caplog):
    database_path, socket_path = supervisor_paths
    supervisor = SearchdSupervisor(database_path=database_path, socket_path=socket_path)

    with caplog.at_level(logging.INFO, logger="zerg.services.searchd_supervisor"):
        supervisor._write_status("starting", ownership="owned", pid=456)
        supervisor._write_status("starting", ownership="owned", pid=456)
        supervisor._write_status("degraded", log_transition=False, ownership="owned", error="transient ping")
        supervisor._write_status("degraded", ownership="none", restart_count=1, last_exit_code=1)

    transitions = [record for record in caplog.records if getattr(record, "event", None) == "supervisor_state_changed"]
    assert [record.status for record in transitions] == ["starting", "degraded"]
    assert transitions[0].tag == "SEARCHD"
    assert transitions[1].last_exit_code == 1


@pytest.mark.asyncio
async def test_searchd_start_failure_is_nonfatal_and_supervision_keeps_retrying(supervisor_paths, monkeypatch):
    database_path, socket_path = supervisor_paths
    supervisor = SearchdSupervisor(database_path=database_path, socket_path=socket_path)

    async def fail_spawn():
        raise OSError("synthetic searchd spawn failure")

    monkeypatch.setattr(supervisor, "_spawn_process", fail_spawn)
    ping = await supervisor.start(readiness_timeout_seconds=0.12)
    assert ping is None
    assert supervisor._task is not None and not supervisor._task.done()
    assert supervisor._restart_count >= 1
    await supervisor.stop()
    assert supervisor._task is None
    assert supervisor._process is None


def test_searchd_paths_fall_back_to_short_private_runtime_dir(tmp_path, monkeypatch):
    from types import SimpleNamespace

    from zerg.services import searchd_supervisor as supervisor_module

    catalog_path = tmp_path / ("deep" * 30) / "longhouse-live.db"
    monkeypatch.setattr(
        supervisor_module,
        "get_settings_unchecked",
        lambda: SimpleNamespace(live_database_url=f"sqlite:///{catalog_path}"),
    )

    database_path, socket_path = supervisor_module.searchd_paths()

    assert database_path == catalog_path.parent / "search.db"
    assert len(os.fsencode(socket_path.with_name(f".{socket_path.name}.tmp.{os.getpid()}"))) < 104
    assert socket_path.parent.stat().st_mode & 0o077 == 0


def test_search_projector_has_background_write_budget(supervisor_paths, monkeypatch):
    monkeypatch.delenv("LONGHOUSE_TEST_CATALOG_RPC_TIMEOUT_SECONDS", raising=False)  # asserts the production default
    database_path, socket_path = supervisor_paths
    supervisor = SearchdSupervisor(database_path=database_path, socket_path=socket_path)

    assert supervisor.client.default_timeout_seconds == 5.0
    assert supervisor.health_client.default_timeout_seconds == 1.0
    assert supervisor.projector_client.default_timeout_seconds == 240.0


@pytest.mark.asyncio
async def test_interactive_search_budget_survives_one_second_read_contention(supervisor_paths, monkeypatch):
    monkeypatch.delenv("LONGHOUSE_TEST_CATALOG_RPC_TIMEOUT_SECONDS", raising=False)  # asserts the production default
    database_path, socket_path = supervisor_paths
    supervisor = SearchdSupervisor(database_path=database_path, socket_path=socket_path)

    async def delayed_call(method, params, timeout_seconds):
        await asyncio.sleep(1.05)
        return {"method": method}

    monkeypatch.setattr(supervisor.client, "_call_once", delayed_call)
    monkeypatch.setattr(supervisor.health_client, "_call_once", delayed_call)

    assert await supervisor.client.call("search.query.v2") == {"method": "search.query.v2"}
    with pytest.raises(CatalogUnavailable, match="deadline exceeded"):
        await supervisor.health_client.call("search.ping.v2")


@pytest.mark.asyncio
async def test_degraded_status_captures_the_crashing_child_traceback(supervisor_paths, monkeypatch):
    """A searchd that dies on startup (e.g. a sqlite3 build too old for a DDL
    option) used to leave only `last_exit_code` behind -- the actual reason
    only ever existed in the child's own stdout/stderr, which nothing read.
    The supervisor must drain and retain enough of it to be diagnosable from
    the status file alone.
    """

    database_path, socket_path = supervisor_paths
    supervisor = SearchdSupervisor(database_path=database_path, socket_path=socket_path)

    marker = 'sqlite3.OperationalError: unrecognized option: "contentless_delete"'

    async def crash_immediately() -> asyncio.subprocess.Process:
        return await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            f"import sys; print({marker!r}, file=sys.stderr); sys.exit(1)",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.STDOUT,
        )

    monkeypatch.setattr(supervisor, "_spawn_process", crash_immediately)
    ping = await supervisor.start(readiness_timeout_seconds=2.0)
    assert ping is None

    deadline = asyncio.get_running_loop().time() + 5.0
    status: dict[str, object] = {}
    while asyncio.get_running_loop().time() < deadline:
        if supervisor.status_path.exists():
            status = json.loads(supervisor.status_path.read_text())
            if status.get("status") == "degraded" and "child_output_tail" in status:
                break
        await asyncio.sleep(0.05)

    await supervisor.stop()

    assert status.get("last_exit_code") == 1
    assert marker in status.get("child_output_tail", "")


@pytest.mark.asyncio
async def test_searchd_supervisor_inprocess_mode_runs_without_subprocess(supervisor_paths):
    database_path, socket_path = supervisor_paths
    supervisor = SearchdSupervisor(
        database_path=database_path,
        socket_path=socket_path,
        inprocess=True,
    )
    try:
        ping = await supervisor.start(readiness_timeout_seconds=10)
        assert ping is not None
        assert ping["ready"] is True
        assert ping["pid"] == os.getpid()
        assert supervisor.ownership == "owned"
        assert supervisor._process is None
        assert supervisor._inprocess_thread is not None and supervisor._inprocess_thread.is_alive()

        result = await supervisor.client.call("search.ping.v2")
        assert result["pid"] == os.getpid()
    finally:
        await supervisor.stop()
        assert supervisor._inprocess_thread is None
        assert not socket_path.exists()


@pytest.mark.asyncio
async def test_new_searchd_waits_for_a_departing_owner_instead_of_crashing(supervisor_paths):
    """A deploy starts the new container's searchd while the old one is still
    shutting down: its socket is already gone but it holds the database lock
    until it exits (up to its supervisor's 5 s SIGKILL). The new searchd used to
    exit 1 ("already owned") and be restarted once or twice per deploy.
    """

    import fcntl

    database_path, socket_path = supervisor_paths
    lock_path = database_path.with_suffix(f"{database_path.suffix}.searchd.lock")
    departing_owner = lock_path.open("a+", encoding="utf-8")
    fcntl.flock(departing_owner.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)

    supervisor = SearchdSupervisor(database_path=database_path, socket_path=socket_path)
    try:
        assert await supervisor.start(readiness_timeout_seconds=1.0) is None
        spawned = supervisor._process
        assert spawned is not None and spawned.returncode is None
        assert json.loads(supervisor.status_path.read_text())["status"] == "starting"

        fcntl.flock(departing_owner.fileno(), fcntl.LOCK_UN)
        departing_owner.close()

        deadline = asyncio.get_running_loop().time() + 15.0
        ping = None
        while ping is None and asyncio.get_running_loop().time() < deadline:
            try:
                ping = await supervisor.client.call("search.ping.v2")
            except CatalogUnavailable:
                await asyncio.sleep(0.05)
        assert ping is not None and ping["ready"] is True
        assert ping["pid"] == spawned.pid
        assert supervisor._restart_count == 0
    finally:
        if not departing_owner.closed:
            departing_owner.close()
        await supervisor.stop()


def test_degraded_transition_logs_the_child_error_line(supervisor_paths, caplog):
    database_path, socket_path = supervisor_paths
    supervisor = SearchdSupervisor(database_path=database_path, socket_path=socket_path)

    with caplog.at_level(logging.INFO, logger="zerg.services.searchd_supervisor"):
        supervisor._write_status(
            "degraded",
            ownership="none",
            restart_count=1,
            last_exit_code=1,
            child_output_tail='Traceback (most recent call last):\n  File "x"\nRuntimeError: searchd database is already owned\n',
        )

    (record,) = [record for record in caplog.records if getattr(record, "event", None) == "supervisor_state_changed"]
    assert record.getMessage().endswith(": child said RuntimeError: searchd database is already owned")
