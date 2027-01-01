"""Shipper end-to-end integration tests.

Verifies the full pipeline:
  session file on disk → longhouse-engine ship --file → /api/agents/ingest → SQLite DB

Strategy
--------
- Spin up the real Rust Runtime Host against a temp SQLite DB (AUTH_DISABLED=1).
- Mint a real device token from the dev browser surface before shipping.
- Run ``longhouse-engine ship --file <fixture>`` using the REPO-LOCAL binary
  (not the one on PATH) so the tests always use the binary built from the
  current source tree.  This prevents stale-binary false confidence.
- Assert the session + events appear via the REST API with exact contract checks.

Fixtures are sanitised real-world session files (no PII):
- ``1dd6c481-....jsonl``   — Claude Code JSONL format
- ``9f0c3c8e-....jsonl``   — Claude non-text tool results
- ``antigravity_legacy_session.json``  — legacy Antigravity JSON chat format
- ``019a4bea-....jsonl``   — Codex CLI JSONL format
- ``antigravity_legacy_drift.json``    — legacy Antigravity JSON with object-typed content (schema drift)
- ``antigravity_legacy_tool_results.json`` — legacy Antigravity tool call + tool result payloads

Marks / skip conditions
-----------------------
- Marked ``integration`` so the normal ``make test`` suite skips them.
- Skipped automatically when the repo-local engine binary is not built.
"""

from __future__ import annotations

import base64
import json
import os
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from datetime import datetime
from datetime import timezone
from pathlib import Path
from uuid import NAMESPACE_URL
from uuid import uuid4
from uuid import uuid5

import pytest
import requests

from zerg.qa.runtime_host import find_longhouse_server_binary

# ---------------------------------------------------------------------------
# Paths
# ---------------------------------------------------------------------------

FIXTURES_DIR = Path(__file__).parent / "fixtures"
BACKEND_DIR = Path(__file__).parent.parent.parent  # server
REPO_ROOT = BACKEND_DIR.parent  # repo root

# Always use the repo-local binary so tests are coupled to the current source
# -- unless LONGHOUSE_ENGINE_BIN names an explicit override (the repo-wide
# convention for "use this engine instead", e.g. scripts/qa/*.py and
# server/zerg/services/cursor_hooks.py). The engine/server compatibility
# smoke points this at a previously *released*
# engine binary to prove the candidate server still accepts it.
_engine_bin_override = os.environ.get("LONGHOUSE_ENGINE_BIN", "").strip()
if _engine_bin_override:
    ENGINE_BIN = Path(_engine_bin_override)
else:
    _cargo_profile = os.environ.get("CARGO_PROFILE", "release")
    _artifact_resolver = REPO_ROOT / "scripts" / "build" / "cargo.py"
    _resolved_engine = subprocess.run(
        [
            sys.executable,
            str(_artifact_resolver),
            "artifact",
            "--profile",
            _cargo_profile,
            "--bin",
            "longhouse-engine",
        ],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    ENGINE_BIN = (
        Path(_resolved_engine.stdout.strip())
        if _resolved_engine.returncode == 0
        else (REPO_ROOT / ".build" / "cargo-target" / _cargo_profile / "longhouse-engine")
    )

# Fixture filenames.
CLAUDE_FIXTURE = "1dd6c481-7d7b-498a-b492-c33c917889b9.jsonl"
CLAUDE_NON_TEXT_TOOL_RESULTS_FIXTURE = "9f0c3c8e-0b6e-4c2d-9b93-5ab2ebf3e101.jsonl"
ANTIGRAVITY_LEGACY_FIXTURE = "antigravity_legacy_session.json"
ANTIGRAVITY_LEGACY_DRIFT_FIXTURE = "antigravity_legacy_drift.json"
ANTIGRAVITY_LEGACY_TOOL_RESULTS_FIXTURE = "antigravity_legacy_tool_results.json"
CODEX_FIXTURE = "019a4bea-3f39-7fe1-b132-6c14579e806c.jsonl"

# Expected session IDs — must match the fixture files exactly.
CLAUDE_SESSION_ID = "1dd6c481-7d7b-498a-b492-c33c917889b9"
CLAUDE_NON_TEXT_TOOL_RESULTS_SESSION_ID = "9f0c3c8e-0b6e-4c2d-9b93-5ab2ebf3e101"
ANTIGRAVITY_LEGACY_SESSION_ID = "5053c934-f66d-4fea-96af-f95181de5986"
ANTIGRAVITY_LEGACY_DRIFT_SESSION_ID = "d1f7b8a2-3e4c-4f56-a789-012345678901"
ANTIGRAVITY_LEGACY_TOOL_RESULTS_SESSION_ID = "f2b84f4d-9149-4ed8-8d65-9dc0b6b0fbe2"
CODEX_SESSION_ID = "019a4bea-3f39-7fe1-b132-6c14579e806c"
OPENCODE_PROVIDER_SESSION_ID = "ses_longhouse_e2e"
OPENCODE_SESSION_ID = str(uuid5(NAMESPACE_URL, f"opencode:{OPENCODE_PROVIDER_SESSION_ID}"))

pytestmark = [
    pytest.mark.integration,
    # Filesystem observation can legitimately consume the 8-second condition
    # budget before teardown gets its separate 5-second graceful-exit window.
    # The module-scoped server's cold start is charged to the first test, and a
    # loaded isolated CI runner can take most of a minute to reach readyz.
    pytest.mark.timeout(90),
]


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _capture_paths(capture_dir: Path, name: str) -> tuple[Path, Path]:
    capture_dir.mkdir(parents=True, exist_ok=True)
    return capture_dir / f"{name}.stdout.log", capture_dir / f"{name}.stderr.log"


def _popen_captured(
    argv: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    capture_dir: Path,
    name: str,
) -> subprocess.Popen:
    """Start a long-lived process with its output in files, never in a pipe.

    A pipe holds 64 KiB and nothing here reads one while the process runs: the
    server fixture only reads on a readiness failure, and a daemon's pipe is
    read after it is killed. The uvicorn tree (plus the catalogd and searchd
    children that inherit the same descriptors) writes access, warning and
    supervisor lines for the whole module, so once the buffer fills the server
    blocks inside write() and stops answering every request while still holding
    its port. That is indistinguishable from a hung host: capability
    negotiation, reads and `ship` all time out against a process that is alive.
    Files never apply backpressure, and they survive the process for diagnosis.
    """

    stdout_path, stderr_path = _capture_paths(capture_dir, name)
    stdout_handle = stdout_path.open("wb")
    stderr_handle = stderr_path.open("wb")
    proc = subprocess.Popen(
        argv,
        cwd=cwd,
        env=env,
        stdout=stdout_handle,
        stderr=stderr_handle,
        # Lead a process group: these spawn children a leader-only signal never
        # reaches.
        start_new_session=True,
    )
    proc._longhouse_capture = (stdout_handle, stderr_handle, stdout_path, stderr_path)  # type: ignore[attr-defined]
    return proc


def _captured_output(proc: subprocess.Popen, *, tail: int | None = None) -> str:
    capture = getattr(proc, "_longhouse_capture", None)
    if capture is None:
        return ""
    stdout_handle, stderr_handle, stdout_path, stderr_path = capture
    for handle in (stdout_handle, stderr_handle):
        try:
            handle.flush()
        except (ValueError, OSError):
            pass
    text = ""
    for path in (stdout_path, stderr_path):
        try:
            text += path.read_text(errors="replace")
        except OSError:
            pass
    return text[-tail:] if tail is not None else text


def _close_capture(proc: subprocess.Popen) -> None:
    capture = getattr(proc, "_longhouse_capture", None)
    if capture is None:
        return
    for handle in capture[:2]:
        try:
            handle.close()
        except (ValueError, OSError):
            pass


def _wait_ready(url: str, proc: subprocess.Popen[str], timeout: float = 60.0) -> None:
    deadline = time.monotonic() + timeout
    last_observation = "no response"
    while time.monotonic() < deadline:
        try:
            r = requests.get(f"{url}/api/readyz", timeout=1)
            if r.status_code == 200:
                return
            last_observation = f"HTTP {r.status_code}: {r.text[:200]}"
        except requests.exceptions.RequestException as exc:
            last_observation = type(exc).__name__
            if proc.poll() is not None:
                break
        time.sleep(0.25)

    # Stop the tree first so nothing is still appending while this is read.
    _terminate_group(proc)
    stderr_tail = _captured_output(proc, tail=4000).strip()

    detail = f"\nServer output:\n{stderr_tail}" if stderr_tail else ""
    raise TimeoutError(f"Server at {url} did not become ready within {timeout}s (last: {last_observation}).{detail}")


def _server_url(server: str | dict[str, str]) -> str:
    return server["url"] if isinstance(server, dict) else server


def _server_output_detail(server: str | dict[str, object], *, tail: int = 4000) -> str:
    """Tail of the Runtime Host's own output, for failures that blame the host.

    Every timeout in this module is a claim about the server, and until this
    existed the server's logs were unreadable while it ran, so a wedged host and
    a slow one looked identical in CI.
    """

    proc = server.get("proc") if isinstance(server, dict) else None
    if proc is None:
        return ""
    text = _captured_output(proc, tail=tail).strip()
    return f"\nRuntime Host output (tail):\n{text}" if text else ""


def _server_token(server: str | dict[str, str]) -> str:
    if isinstance(server, dict):
        return server["token"]
    raise RuntimeError("Device token missing for machine-auth integration test")


def _mint_device_token(url: str) -> str:
    response = requests.post(
        f"{url}/api/devices/tokens",
        json={"device_id": "shipper-e2e"},
        timeout=5,
    )
    response.raise_for_status()
    payload = response.json()
    token = payload.get("token")
    assert isinstance(token, str) and token.startswith("zdt_"), payload
    return token


def _ship(fixture: str, server: str | dict[str, str], provider: str, engine_db: Path) -> dict:
    """Run ``longhouse-engine ship --file`` using the repo-local binary."""
    url = _server_url(server)
    token = _server_token(server)
    if isinstance(server, dict):
        engine_db = Path(server["db_path"]).parent / f"engine-{provider}-{Path(fixture).stem}.db"
    # `ship --file` is one-shot: it does not retry. The server answers a stalled
    # storage worker or catalog write with 503 (Retry-After, "retry the same
    # envelope"), which the long-running shipper retries. Do the same here so a
    # loaded CI guest does not fail the test for what is documented backpressure.
    for attempt in range(5):
        result = subprocess.run(
            [
                str(ENGINE_BIN),
                "ship",
                "--file",
                str(FIXTURES_DIR / fixture),
                "--url",
                url,
                "--token",
                token,
                "--provider",
                provider,
                "--db",
                str(engine_db),
                "--machine-name",
                "shipper-e2e",
                "--json",
            ],
            capture_output=True,
            text=True,
            timeout=30,
        )
        if result.returncode == 0 or "503 Service Unavailable" not in result.stderr:
            break
        time.sleep(2.0 * (attempt + 1))
    assert result.returncode == 0, f"longhouse-engine exited {result.returncode}\nstdout: {result.stdout}\nstderr: {result.stderr}"
    summary = json.loads(result.stdout[result.stdout.find("{") :])
    assert summary["status"] == "ok", summary
    return summary


def _create_opencode_db(home: Path) -> Path:
    db_path = home / ".local" / "share" / "opencode" / "opencode.db"
    db_path.parent.mkdir(parents=True)
    with sqlite3.connect(db_path) as conn:
        conn.executescript(
            """
            CREATE TABLE session (
                id text PRIMARY KEY,
                parent_id text,
                directory text,
                path text,
                title text,
                version text,
                time_created integer NOT NULL,
                time_updated integer NOT NULL
            );
            CREATE TABLE message (
                id text PRIMARY KEY,
                session_id text NOT NULL,
                time_created integer NOT NULL,
                time_updated integer NOT NULL,
                data text NOT NULL
            );
            CREATE TABLE part (
                id text PRIMARY KEY,
                message_id text NOT NULL,
                session_id text NOT NULL,
                time_created integer NOT NULL,
                time_updated integer NOT NULL,
                data text NOT NULL
            );
            """
        )
        conn.execute(
            """
            INSERT INTO session (id, parent_id, directory, path, title, version, time_created, time_updated)
            VALUES (?, NULL, ?, ?, ?, ?, ?, ?)
            """,
            (
                OPENCODE_PROVIDER_SESSION_ID,
                "/tmp/opencode-work",
                "tmp/opencode-work",
                "OpenCode e2e",
                "1.15.7",
                1_779_000_000_000,
                1_779_000_001_300,
            ),
        )
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?)",
            (
                "msg_user",
                OPENCODE_PROVIDER_SESSION_ID,
                1_779_000_000_010,
                1_779_000_000_020,
                json.dumps({"role": "user"}),
            ),
        )
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, ?)",
            (
                "prt_user",
                "msg_user",
                OPENCODE_PROVIDER_SESSION_ID,
                1_779_000_000_011,
                1_779_000_000_011,
                json.dumps({"type": "text", "text": "hello from opencode e2e"}),
            ),
        )
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, ?)",
            (
                "prt_file",
                "msg_user",
                OPENCODE_PROVIDER_SESSION_ID,
                1_779_000_000_012,
                1_779_000_000_012,
                json.dumps(
                    {
                        "type": "file",
                        "mime": "image/png",
                        "filename": "clipboard",
                        "url": "data:image/png;base64," + ("A" * 900),
                        "source": {
                            "type": "file",
                            "path": "clipboard",
                            "text": {"value": "[Image 1]", "start": 0, "end": 9},
                        },
                    }
                ),
            ),
        )
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?)",
            (
                "msg_assistant",
                OPENCODE_PROVIDER_SESSION_ID,
                1_779_000_000_100,
                1_779_000_001_300,
                json.dumps({"role": "assistant"}),
            ),
        )
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, ?)",
            (
                "prt_tool",
                "msg_assistant",
                OPENCODE_PROVIDER_SESSION_ID,
                1_779_000_000_110,
                1_779_000_000_190,
                json.dumps(
                    {
                        "type": "tool",
                        "tool": "bash",
                        "callID": "call_opencode_e2e",
                        "state": {
                            "status": "completed",
                            "input": {"command": "pwd"},
                            "output": "/tmp/opencode-work\n",
                        },
                    }
                ),
            ),
        )
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, ?)",
            (
                "prt_patch",
                "msg_assistant",
                OPENCODE_PROVIDER_SESSION_ID,
                1_779_000_000_500,
                1_779_000_000_500,
                json.dumps(
                    {
                        "type": "patch",
                        "hash": "abc123",
                        "files": ["/tmp/opencode-work/a.txt", "/tmp/opencode-work/b.txt"],
                    }
                ),
            ),
        )
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?, ?)",
            (
                "prt_text",
                "msg_assistant",
                OPENCODE_PROVIDER_SESSION_ID,
                1_779_000_001_200,
                1_779_000_001_300,
                json.dumps({"type": "text", "text": "opencode e2e done"}),
            ),
        )
    return db_path


def _ship_opencode_sqlite(server: str | dict[str, str], tmp_path: Path, engine_db: Path) -> None:
    if isinstance(server, dict):
        home = Path(server["db_path"]).parent / "opencode-home"
        engine_db = Path(server["db_path"]).parent / "engine-opencode.db"
    else:
        home = tmp_path / "opencode-home"
    shutil.rmtree(home, ignore_errors=True)
    _create_opencode_db(home)
    env = {
        **os.environ,
        "HOME": str(home),
        "LONGHOUSE_HOME": str(home / ".longhouse"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
    }
    result = subprocess.run(
        [
            str(ENGINE_BIN),
            "ship",
            "--url",
            _server_url(server),
            "--token",
            _server_token(server),
            "--provider",
            "opencode",
            "--db",
            str(engine_db),
            "--machine-name",
            "shipper-e2e",
            "--json",
        ],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert result.returncode == 0, f"longhouse-engine exited {result.returncode}\nstdout: {result.stdout}\nstderr: {result.stderr}"


def _get_session(server: str | dict[str, str], session_id: str) -> dict | None:
    r = requests.get(
        f"{_server_url(server)}/api/agents/sessions/{session_id}",
        headers={"X-Agents-Token": _server_token(server)},
        timeout=5,
    )
    if r.status_code == 404:
        return None
    r.raise_for_status()
    return r.json()


def _get_events(server: str | dict[str, str], session_id: str) -> list[dict]:
    if isinstance(server, dict):
        response = requests.get(
            f"{_server_url(server)}/api/agents/storage/v2/sessions/{session_id}/events",
            headers={"X-Agents-Token": _server_token(server)},
            timeout=5,
        )
        if response.status_code != 404:
            response.raise_for_status()
            payload = response.json()
            return payload.get("events", payload) if isinstance(payload, dict) else payload
        return [
            dict(row)
            for row in _sqlite_rows(
                server,
                "SELECT * FROM events WHERE session_id = ? ORDER BY id",
                (session_id,),
            )
        ]
    r = requests.get(
        f"{_server_url(server)}/api/agents/sessions/{session_id}/events",
        headers={"X-Agents-Token": _server_token(server)},
        timeout=5,
    )
    r.raise_for_status()
    data = r.json()
    return data.get("events", data) if isinstance(data, dict) else data


def _wait_for_session_events(
    server: str | dict[str, str],
    session_id: str,
    *,
    min_events: int,
    # The daemon's startup capability negotiation is 4 attempts, each a 5s
    # request timeout plus a 5s backoff (engine/src/shipping/client.rs), so a
    # host that is slow to answer the first probe legitimately delays the first
    # shipped envelope by ~40s. An 8s wait asserted a readiness contract the
    # engine never offered and failed the whole suite together whenever the
    # runner was loaded enough to lose attempt 1. The loop still returns as
    # soon as the events arrive, so a healthy run is unchanged.
    timeout: float = 60.0,
) -> list[dict]:
    http = requests.Session()
    http.trust_env = False
    deadline = time.monotonic() + timeout
    last_error = None
    while time.monotonic() < deadline:
        try:
            if isinstance(server, dict):
                events = _get_events(server, session_id)
                if len(events) >= min_events:
                    return events
                time.sleep(0.1)
                continue
            session_response = http.get(
                f"{_server_url(server)}/api/agents/sessions/{session_id}",
                headers={"X-Agents-Token": _server_token(server)},
                timeout=1,
            )
            if session_response.status_code != 404:
                session_response.raise_for_status()
                events_response = http.get(
                    f"{_server_url(server)}/api/agents/sessions/{session_id}/events",
                    headers={"X-Agents-Token": _server_token(server)},
                    timeout=1,
                )
                events_response.raise_for_status()
                data = events_response.json()
                events = data.get("events", data) if isinstance(data, dict) else data
                if len(events) >= min_events:
                    return events
        except Exception as exc:
            last_error = exc
        time.sleep(0.1)

    raise AssertionError(
        f"Timed out waiting for {min_events} events for {session_id}; last_error={last_error!r}{_server_output_detail(server)}"
    )


def _wait_for_log_contains(log_dir: Path, needle: str, *, timeout: float = 60.0) -> str:
    # Same startup-negotiation window as _wait_for_session_events above: the
    # line being waited for is usually written after the daemon's first
    # successful ship.
    deadline = time.monotonic() + timeout
    last_text = ""
    while time.monotonic() < deadline:
        texts = []
        for path in sorted(log_dir.glob("engine.log.*")):
            texts.append(path.read_text(errors="replace"))
        last_text = "\n".join(texts)
        if needle in last_text:
            return last_text
        time.sleep(0.1)
    raise AssertionError(f"Timed out waiting for engine log to contain {needle!r}\n{last_text}")


def _wait_for_journal_id(journal_path: Path) -> str:
    """The engine creates the journal file before it commits the schema, so wait
    for the row rather than the file. Read-only, so this never creates the file."""
    deadline = time.monotonic() + 30
    while True:
        try:
            with closing(sqlite3.connect(f"{journal_path.as_uri()}?mode=ro", uri=True, timeout=10)) as journal:
                return journal.execute("SELECT id FROM meta").fetchone()[0]
        except sqlite3.OperationalError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.1)


def _wait_for_startup_scan(log_dir: Path) -> None:
    # "Daemon ready" is logged before the startup scan runs, and a line appended
    # during it can ship from the scan, on the repair lane. The seal ends it.
    _wait_for_log_contains(log_dir, "Sealed durable transcript reconciliation coverage")


def _read_engine_logs(log_dir: Path) -> str:
    return "\n".join(path.read_text(errors="replace") for path in sorted(log_dir.glob("engine.log.*")))


def _wait_for_logs_contain(log_dir: Path, *needles: str, timeout: float = 60.0) -> str:
    # The server serves a session's events as soon as it accepts the envelope,
    # which is before the engine has logged the completed ship (that line is
    # written after the POST returns), so asserting on the engine log right
    # after _wait_for_session_events returned raced: the release validation of
    # v0.1.59 failed on it with the events served at 01.360 and the log line
    # not yet written when the engine was terminated at 01.361. Wait for all
    # the lines, and report the ones still missing.
    deadline = time.monotonic() + timeout
    logs = ""
    while time.monotonic() < deadline:
        logs = _read_engine_logs(log_dir)
        if all(needle in logs for needle in needles):
            return logs
        time.sleep(0.1)
    missing = [needle for needle in needles if needle not in logs]
    raise AssertionError(f"Timed out waiting for engine log to contain {missing!r}\n{logs}")


def _export_session(server: str | dict[str, str], session_id: str) -> bytes:
    r = requests.get(
        f"{_server_url(server)}/api/agents/sessions/{session_id}/export",
        headers={"X-Agents-Token": _server_token(server)},
        timeout=10,
    )
    r.raise_for_status()
    return r.content


def _sqlite_rows(server: dict[str, str], query: str, params: tuple[object, ...] = ()) -> list[sqlite3.Row]:
    with sqlite3.connect(server["db_path"]) as conn:
        conn.row_factory = sqlite3.Row
        return conn.execute(query, params).fetchall()


def _start_connect_daemon(
    server: dict[str, str],
    tmp_path: Path,
    *,
    project_name: str,
    machine_name: str,
    create_codex_root: bool = False,
    extra_env: dict[str, str] | None = None,
) -> dict:
    session_id = str(uuid4())
    home = tmp_path / "home"
    claude_root = home / ".claude"
    projects_dir = claude_root / "projects" / project_name
    projects_dir.mkdir(parents=True)
    if create_codex_root:
        (home / ".codex" / "sessions").mkdir(parents=True)
    transcript = projects_dir / f"{session_id}.jsonl"
    transcript.touch()
    longhouse_home = Path("/tmp") / f"lh-e2e-{session_id[:8]}"
    log_dir = tmp_path / "logs"

    env = {
        **os.environ,
        "HOME": str(home),
        "CLAUDE_CONFIG_DIR": str(claude_root),
        "CODEX_HOME": str(home / ".codex"),
        "LONGHOUSE_HOME": str(longhouse_home),
        "LONGHOUSE_LOG_DIR": str(log_dir),
        **(extra_env or {}),
    }
    proc = _popen_captured(
        [
            str(ENGINE_BIN),
            "connect",
            "--url",
            _server_url(server),
            "--token",
            _server_token(server),
            "--db",
            str(tmp_path / "engine.db"),
            "--compression",
            "gzip",
            "--fallback-scan-secs",
            "300",
            "--spool-replay-secs",
            "300",
            "--machine-name",
            machine_name,
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_dir=tmp_path / "process-output",
        name=f"daemon-{machine_name}",
    )
    return {
        "session_id": session_id,
        "home": home,
        "transcript": transcript,
        "proc": proc,
        "log_dir": log_dir,
        "longhouse_home": longhouse_home,
    }


def _terminate_group(proc: subprocess.Popen, grace: float = 5.0) -> None:
    """Stop a spawned process and everything it started, then reap the leader.

    Signalling only the leader is what leaked: `uv run uvicorn` execs a python
    that goes on to spawn catalogd, searchd and a pool of multiprocessing
    workers. `proc.terminate()` reaches `uv` and nothing else, so the tree
    survives, reparents to launchd and never exits. 42 runtime hosts, 36
    catalogd/searchd and 126 multiprocessing forks accumulated this way over
    about seven days.

    Requires the process to have been started with `start_new_session=True`, so
    it leads its own group and the signal cannot escape to unrelated work.
    """
    # The group id is the leader's pid, because these are all started with
    # start_new_session=True. Use that rather than getpgid(), which fails once
    # the leader is reaped and would leave the rest of the tree unsignalled.
    pgid = proc.pid

    def group_alive() -> bool:
        try:
            os.killpg(pgid, 0)
            return True
        except ProcessLookupError:
            return False
        except PermissionError:
            return True

    def signal_group(sig) -> None:
        try:
            os.killpg(pgid, sig)
        except (ProcessLookupError, PermissionError):
            pass

    # Signal unconditionally. Gating on `proc.poll() is None` meant that a
    # leader which had already exited left its children running untouched.
    signal_group(signal.SIGTERM)

    # Reap the leader so it stops being a zombie, then wait on the *group*.
    # Waiting only for the leader was the bug: `uv` exiting says nothing about
    # the uvicorn tree it started, so escalation never fired for the processes
    # that actually leaked.
    try:
        proc.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        pass

    deadline = time.monotonic() + grace
    while group_alive() and time.monotonic() < deadline:
        time.sleep(0.05)

    if group_alive():
        signal_group(signal.SIGKILL)
        deadline = time.monotonic() + grace
        while group_alive() and time.monotonic() < deadline:
            time.sleep(0.05)

    # Always reap: a killed-but-unwaited child stays a defunct entry.
    if proc.poll() is None:
        proc.kill()
    try:
        proc.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        pass


def _terminate_process(proc: subprocess.Popen[str]) -> str:
    _terminate_group(proc)
    output = _captured_output(proc)
    _close_capture(proc)
    return output


# ---------------------------------------------------------------------------
# Server fixture (module-scoped — started once, shared across all tests)
# ---------------------------------------------------------------------------


@pytest.fixture(scope="module")
def server(tmp_path_factory):
    """Start the real Rust Runtime Host backed by a temp SQLite DB."""
    if not ENGINE_BIN.exists():
        if _engine_bin_override:
            pytest.fail(f"LONGHOUSE_ENGINE_BIN engine binary not found at {ENGINE_BIN}.")
        pytest.fail(
            f"Repo-local engine binary not found at {ENGINE_BIN}.\n"
            "Run: python3 scripts/build/cargo.py exec -- build "
            "--manifest-path engine/Cargo.toml --release"
        )

    db_path = tmp_path_factory.mktemp("shipper_e2e") / "test.db"
    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"

    env = {
        **os.environ,
        "AUTH_DISABLED": "1",
        "DATABASE_URL": f"sqlite:///{db_path}",
        "LLM_DISABLED": "1",
        "FERNET_SECRET": os.environ.get(
            "FERNET_SECRET",
            base64.urlsafe_b64encode(os.urandom(32)).decode(),
        ),
    }
    # These requests exercise the real catalog, not the unit-test shortcut.
    env.pop("TESTING", None)

    proc = _popen_captured(
        [
            str(find_longhouse_server_binary(REPO_ROOT)),
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--database",
            str(db_path),
            "--data-dir",
            str(db_path.parent),
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_dir=db_path.parent / "process-output",
        name="runtime-host",
    )

    try:
        _wait_ready(base_url, proc)
        yield {
            "url": base_url,
            "token": _mint_device_token(base_url),
            "db_path": str(db_path),
            "proc": proc,
        }
    finally:
        _terminate_group(proc)
        _close_capture(proc)


# ---------------------------------------------------------------------------
# Claude tests
# ---------------------------------------------------------------------------


def test_connect_daemon_ships_claude_transcript_from_filesystem_watch(server, tmp_path):
    """Daemon connect mode ships a new transcript from the filesystem watcher hot lane."""
    session_id = str(uuid4())
    home = tmp_path / "home"
    claude_root = home / ".claude"
    projects_dir = claude_root / "projects" / "watcher-project"
    projects_dir.mkdir(parents=True)
    transcript = projects_dir / f"{session_id}.jsonl"
    transcript.touch()
    engine_db = tmp_path / "engine.db"
    longhouse_home = Path("/tmp") / f"lh-e2e-{session_id[:8]}"
    log_dir = tmp_path / "logs"

    env = {
        **os.environ,
        "HOME": str(home),
        "CLAUDE_CONFIG_DIR": str(claude_root),
        "LONGHOUSE_HOME": str(longhouse_home),
        "LONGHOUSE_LOG_DIR": str(log_dir),
    }
    proc = _popen_captured(
        [
            str(ENGINE_BIN),
            "connect",
            "--url",
            _server_url(server),
            "--token",
            _server_token(server),
            "--db",
            str(engine_db),
            "--compression",
            "gzip",
            "--fallback-scan-secs",
            "300",
            "--spool-replay-secs",
            "300",
            "--machine-name",
            "shipper-e2e",
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_dir=tmp_path / "process-output",
        name="daemon-shipper-e2e",
    )

    try:
        _wait_for_startup_scan(log_dir)
        fixture_text = (FIXTURES_DIR / CLAUDE_FIXTURE).read_text()
        with transcript.open("a") as f:
            f.write(fixture_text.replace(CLAUDE_SESSION_ID, session_id))
            f.flush()
            os.fsync(f.fileno())
        os.utime(transcript, None)

        events = _wait_for_session_events(server, session_id, min_events=2)
        assert len(events) >= 2
        _wait_for_logs_contain(log_dir, 'lane="live"')
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"daemon watcher integration failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(longhouse_home, ignore_errors=True)


@pytest.mark.parametrize(
    "hot_recheck",
    [
        "on",
        # The negative control takes about a minute, so it runs only when asked
        # for by name: PYTEST_ADDOPTS="-k lost_event_control" make test-shipper-e2e
        pytest.param("off", id="off-lost_event_control"),
    ],
)
def test_lost_file_event_is_repaired_by_the_hot_recheck(server, tmp_path, hot_recheck, request):
    """An append whose file event is lost still ships in seconds.

    The `watcher_drop_repeat_events` fault delivers each transcript's first event
    and drops the rest. With the hot re-check off (the engine before it existed)
    the append waits for a reconciliation scan, so the control appends after the
    startup scan has run and asserts nothing arrives in 20s.
    """
    if hot_recheck == "off" and "lost_event_control" not in (request.config.option.keyword or ""):
        pytest.skip("negative control; select it with -k lost_event_control")
    faults = "watcher_drop_repeat_events" + (",hot_recheck_off" if hot_recheck == "off" else "")
    session_id = str(uuid4())
    home = tmp_path / "home"
    claude_root = home / ".claude"
    projects_dir = claude_root / "projects" / "lost-event-project"
    projects_dir.mkdir(parents=True)
    transcript = projects_dir / f"{session_id}.jsonl"
    longhouse_home = Path("/tmp") / f"lh-e2e-{session_id[:8]}"
    log_dir = tmp_path / "logs"
    env = {
        **os.environ,
        "HOME": str(home),
        "CLAUDE_CONFIG_DIR": str(claude_root),
        "LONGHOUSE_HOME": str(longhouse_home),
        "LONGHOUSE_LOG_DIR": str(log_dir),
        "LONGHOUSE_QA_FAULT": faults,
    }
    proc = _popen_captured(
        [
            str(ENGINE_BIN),
            "connect",
            "--url",
            _server_url(server),
            "--token",
            _server_token(server),
            "--db",
            str(tmp_path / "engine.db"),
            "--compression",
            "gzip",
            "--fallback-scan-secs",
            "300",
            "--spool-replay-secs",
            "300",
            "--machine-name",
            "shipper-e2e",
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_dir=tmp_path / "process-output",
        name=f"daemon-lost-event-{hot_recheck}",
    )
    try:
        _wait_for_log_contains(log_dir, "Daemon ready")
        user_line, reply_line = (FIXTURES_DIR / CLAUDE_FIXTURE).read_text().replace(CLAUDE_SESSION_ID, session_id).splitlines(keepends=True)
        with transcript.open("a") as f:
            f.write(user_line)
        _wait_for_session_events(server, session_id, min_events=1)
        if hot_recheck == "off":
            # Let the one-off startup scan (30s after start) pass, so only the
            # 300s periodic scan could still find the append.
            time.sleep(35)
        with transcript.open("a") as f:
            f.write(reply_line)
        appended_at = time.monotonic()
        if hot_recheck == "on":
            _wait_for_session_events(server, session_id, min_events=2, timeout=10)
            print(f"lost-event repair latency: {time.monotonic() - appended_at:.2f}s")
        else:
            with pytest.raises(AssertionError, match="Timed out"):
                _wait_for_session_events(server, session_id, min_events=2, timeout=20)
            print("lost-event control: append not shipped within 20s with the hot re-check off")
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"lost-event integration failed ({hot_recheck}): {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(longhouse_home, ignore_errors=True)


def _stamped_now(text: str) -> str:
    """A fixture transcript as a session that is happening now.

    The fixtures record January 2026; a scope that starts "from now on" (rightly)
    reads that as an old session, whenever the file was written.
    """
    # Millisecond precision like the providers': a whole-second stamp can fall
    # before a scope that started earlier in the same second.
    now = datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
    return re.sub(r'"timestamp":"[^"]+"', f'"timestamp":"{now}"', text)


def _facade_bin() -> Path | None:
    """The native ``longhouse`` CLI built beside the engine, when there is one."""
    facade = ENGINE_BIN.parent / "longhouse"
    return facade if facade.exists() else None


def _choose_scope(longhouse_home: Path, *args: str, home: Path | None = None) -> None:
    """Run ``longhouse machine scope`` the way a person (or the installer) does."""
    facade = _facade_bin()
    if facade is None:
        pytest.fail(f"native longhouse CLI not built beside {ENGINE_BIN}")
    result = subprocess.run(
        [str(facade), "machine", "scope", *args],
        env={
            **os.environ,
            "LONGHOUSE_HOME": str(longhouse_home),
            "LONGHOUSE_ENGINE_BIN": str(ENGINE_BIN),
            **({"HOME": str(home)} if home else {}),
        },
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, f"longhouse machine scope {args} failed\nstdout: {result.stdout}\nstderr: {result.stderr}"


def test_connected_machine_imports_only_new_sessions_until_the_scope_is_widened(server, tmp_path):
    """A machine that connected and never chose ships nothing old.

    The GTM promise: a stranger's old transcripts (employer code included) are
    not imported at first connect. Sessions started afterwards ship live, and
    widening the scope later backfills exactly what became eligible. A second
    account's folder is outside all of that until its owner names it.
    """
    home = tmp_path / "home"
    claude_root = home / ".claude"
    fixture_text = (FIXTURES_DIR / CLAUDE_FIXTURE).read_text()

    work_root = home / ".claude-work"

    def write_session(project: str, *, happening_now: bool = False, root: Path = claude_root) -> tuple[str, Path]:
        session_id = str(uuid4())
        transcript = root / "projects" / project / f"{session_id}.jsonl"
        transcript.parent.mkdir(parents=True, exist_ok=True)
        text = fixture_text.replace(CLAUDE_SESSION_ID, session_id)
        transcript.write_text(_stamped_now(text) if happening_now else text)
        return session_id, transcript

    # Two sessions that predate the machine's connection, in different folders.
    # Their transcripts record cwd /tmp/longhouse-test (the fixture's folder).
    old_id, _ = write_session("old-project")
    work_id, _ = write_session("client-project", root=work_root)
    time.sleep(0.3)

    longhouse_home = Path("/tmp") / f"lh-scope-{old_id[:8]}"
    (longhouse_home / "machine").mkdir(parents=True)
    # "Connected": the installer, `longhouse auth` and Desktop setup all leave
    # a stored Runtime Host address. No scope was ever chosen.
    (longhouse_home / "machine" / "state.json").write_text(json.dumps({"runtime_url": _server_url(server)}))
    log_dir = tmp_path / "logs"
    env = {
        **os.environ,
        "HOME": str(home),
        "CLAUDE_CONFIG_DIR": str(claude_root),
        "LONGHOUSE_HOME": str(longhouse_home),
        "LONGHOUSE_LOG_DIR": str(log_dir),
    }
    proc = _popen_captured(
        [
            str(ENGINE_BIN),
            "connect",
            "--url",
            _server_url(server),
            "--token",
            _server_token(server),
            "--db",
            str(tmp_path / "engine.db"),
            "--compression",
            "gzip",
            "--fallback-scan-secs",
            "300",
            "--spool-replay-secs",
            "300",
            "--machine-name",
            "shipper-e2e",
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_dir=tmp_path / "process-output",
        name="daemon-scope-e2e",
    )
    try:
        _wait_for_log_contains(log_dir, "Daemon ready")
        # The first-run answer is written down and stated in the log.
        stored = json.loads((longhouse_home / "machine" / "import-scope.json").read_text())
        assert stored["chosen_via"] == "default" and stored["since"] is not None and stored["projects"] == []
        # The startup scan saw the old session and left it out on purpose.
        _wait_for_log_contains(log_dir, "Import scope kept local sources out of this scan")

        # A session started after the scope ships live.
        new_id, _ = write_session("new-project", happening_now=True)
        assert len(_wait_for_session_events(server, new_id, min_events=2)) >= 2
        # By now the old one has had every chance to ship; it did not.
        assert _get_session(server, old_id) is None

        # Widening the scope backfills the old session without a restart.
        _choose_scope(longhouse_home, "--since", "all")
        assert len(_wait_for_session_events(server, old_id, min_events=2)) >= 2
        assert json.loads((longhouse_home / "machine" / "import-scope.json").read_text())["since"] is None

        # Everything on this computer does not mean a second account.
        assert _get_session(server, work_id) is None
        # Turning it on imports its history and follows it live, no restart.
        _choose_scope(longhouse_home, "--account", str(work_root), home=home)
        assert len(_wait_for_session_events(server, work_id, min_events=2)) >= 2
        live_id, _ = write_session("client-live", happening_now=True, root=work_root)
        assert len(_wait_for_session_events(server, live_id, min_events=2)) >= 2
        # Turning it off stops it; the default account carries on.
        _choose_scope(longhouse_home, "--no-accounts", home=home)
        _wait_for_log_contains(log_dir, "Stopped reading a provider transcript root")
        late_id, _ = write_session("client-late", happening_now=True, root=work_root)
        after_id, _ = write_session("after-project", happening_now=True)
        assert len(_wait_for_session_events(server, after_id, min_events=2)) >= 2
        assert _get_session(server, late_id) is None
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"scope integration failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(longhouse_home, ignore_errors=True)


def test_project_opt_in_backfills_only_that_projects_old_sessions(server, tmp_path):
    """`--project` brings back one folder's history and nothing else."""
    home = tmp_path / "home"
    claude_root = home / ".claude"
    fixture_text = (FIXTURES_DIR / CLAUDE_FIXTURE).read_text()
    project_dir = tmp_path / "opted-in-project"
    other_dir = tmp_path / "other-project"
    project_dir.mkdir()
    other_dir.mkdir()

    def write_old_session(folder: Path) -> str:
        session_id = str(uuid4())
        transcript = claude_root / "projects" / folder.name / f"{session_id}.jsonl"
        transcript.parent.mkdir(parents=True, exist_ok=True)
        transcript.write_text(fixture_text.replace(CLAUDE_SESSION_ID, session_id).replace("/tmp/longhouse-test", str(folder.resolve())))
        return session_id

    opted_in_id = write_old_session(project_dir)
    other_id = write_old_session(other_dir)
    time.sleep(0.3)

    longhouse_home = Path("/tmp") / f"lh-scope-{opted_in_id[:8]}"
    (longhouse_home / "machine").mkdir(parents=True)
    (longhouse_home / "machine" / "state.json").write_text(json.dumps({"runtime_url": _server_url(server)}))
    log_dir = tmp_path / "logs"
    env = {
        **os.environ,
        "HOME": str(home),
        "CLAUDE_CONFIG_DIR": str(claude_root),
        "LONGHOUSE_HOME": str(longhouse_home),
        "LONGHOUSE_LOG_DIR": str(log_dir),
    }
    proc = _popen_captured(
        [
            str(ENGINE_BIN),
            "connect",
            "--url",
            _server_url(server),
            "--token",
            _server_token(server),
            "--db",
            str(tmp_path / "engine.db"),
            "--compression",
            "gzip",
            "--fallback-scan-secs",
            "300",
            "--spool-replay-secs",
            "300",
            "--machine-name",
            "shipper-e2e",
        ],
        cwd=REPO_ROOT,
        env=env,
        capture_dir=tmp_path / "process-output",
        name="daemon-scope-project-e2e",
    )
    try:
        _wait_for_log_contains(log_dir, "Import scope kept local sources out of this scan")
        _choose_scope(longhouse_home, "--project", str(project_dir))
        assert len(_wait_for_session_events(server, opted_in_id, min_events=2)) >= 2
        assert _get_session(server, other_id) is None
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"project scope integration failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(longhouse_home, ignore_errors=True)


def _ask_user_transcript_lines(session_id: str) -> tuple[list[dict], dict]:
    initial_lines = [
        {
            "parentUuid": None,
            "isSidechain": False,
            "userType": "external",
            "cwd": "/tmp/longhouse-test",
            "sessionId": session_id,
            "version": "2.0.76",
            "type": "user",
            "uuid": "ask-user-prompt",
            "timestamp": "2026-01-10T12:00:00.000Z",
            "message": {"role": "user", "content": "Choose the implementation path."},
        },
        {
            "parentUuid": "ask-user-prompt",
            "isSidechain": False,
            "userType": "external",
            "cwd": "/tmp/longhouse-test",
            "sessionId": session_id,
            "version": "2.0.76",
            "type": "assistant",
            "uuid": "ask-user-tool-call",
            "timestamp": "2026-01-10T12:00:10.000Z",
            "message": {
                "id": "msg_ask_user",
                "type": "message",
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_ask_user",
                        "name": "AskUserQuestion",
                        "input": {
                            "question": "How should I fix the drag feel?",
                            "choices": ["Use dnd-kit", "Keep inset line"],
                        },
                    }
                ],
                "stop_reason": "tool_use",
            },
        },
    ]
    answer_line = {
        "parentUuid": "ask-user-tool-call",
        "isSidechain": False,
        "userType": "external",
        "cwd": "/tmp/longhouse-test",
        "sessionId": session_id,
        "version": "2.0.76",
        "type": "user",
        "uuid": "ask-user-answer",
        "timestamp": "2026-01-10T12:00:40.000Z",
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "tool_result",
                    "tool_use_id": "toolu_ask_user",
                    "content": "User has answered your questions: Use dnd-kit.",
                }
            ],
        },
    }
    return initial_lines, answer_line


def _write_outbox_presence(
    longhouse_home: Path,
    *,
    session_id: str,
    phase: str,
    transcript: Path,
    index: int,
) -> None:
    outbox_dir = longhouse_home / "agent" / "outbox"
    outbox_dir.mkdir(parents=True, exist_ok=True)
    payload = {
        "session_id": session_id,
        "provider": "claude",
        "state": phase,
        "tool_name": "AskUserQuestion" if phase == "blocked" else "",
        "cwd": "/tmp/longhouse-test",
        "transcript_path": str(transcript),
    }
    (outbox_dir / f"phase-{index}-{phase}.json").write_text(
        json.dumps(payload, separators=(",", ":")),
        encoding="utf-8",
    )


def _phase_matrix_line(session_id: str, phase: str, index: int) -> dict:
    return {
        "parentUuid": None if index == 0 else f"phase-{index - 1}",
        "isSidechain": False,
        "userType": "external",
        "cwd": "/tmp/longhouse-test",
        "sessionId": session_id,
        "version": "2.0.76",
        "type": "assistant",
        "uuid": f"phase-{index}",
        "timestamp": f"2026-01-10T12:01:{index:02d}.000Z",
        "message": {
            "id": f"msg_phase_{index}",
            "type": "message",
            "role": "assistant",
            "content": [
                {
                    "type": "text",
                    "text": f"hot lane append while phase is {phase}",
                }
            ],
        },
    }


def test_connect_daemon_ships_ask_user_answer_append_from_filesystem_watch(server, tmp_path):
    """A blocked AskUserQuestion answer append ships through the filesystem hot lane."""
    daemon = _start_connect_daemon(
        server,
        tmp_path,
        project_name="ask-user-project",
        machine_name="shipper-e2e",
    )
    session_id = daemon["session_id"]
    transcript = daemon["transcript"]
    proc = daemon["proc"]
    log_dir = daemon["log_dir"]
    longhouse_home = daemon["longhouse_home"]
    initial_lines, answer_line = _ask_user_transcript_lines(session_id)

    try:
        _wait_for_startup_scan(log_dir)
        with transcript.open("a") as f:
            for line in initial_lines:
                f.write(json.dumps(line, separators=(",", ":")) + "\n")
            f.flush()
            os.fsync(f.fileno())
        os.utime(transcript, None)

        initial_bytes = transcript.stat().st_size
        initial_events = _wait_for_session_events(server, session_id, min_events=2)
        assert any(
            e["role"] == "assistant" and e.get("tool_name") == "AskUserQuestion" and e.get("tool_call_id") == "toolu_ask_user"
            for e in initial_events
        ), initial_events

        with transcript.open("a") as f:
            f.write(json.dumps(answer_line, separators=(",", ":")) + "\n")
            f.flush()
            os.fsync(f.fileno())
        os.utime(transcript, None)

        final_bytes = transcript.stat().st_size
        events = _wait_for_session_events(server, session_id, min_events=3)
        ask_result = next(
            (
                e
                for e in events
                if e["role"] == "tool"
                and e.get("tool_call_id") == "toolu_ask_user"
                and "Use dnd-kit" in (e.get("tool_output_text") or e.get("content_text") or "")
            ),
            None,
        )
        assert ask_result is not None, events

        _wait_for_logs_contain(log_dir, 'lane="live"', f"bytes_shipped={final_bytes - initial_bytes}")
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"daemon AskUserQuestion watcher integration failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(longhouse_home, ignore_errors=True)


def test_connect_daemon_phase_signals_do_not_gate_filesystem_hot_lane(server, tmp_path):
    """Filesystem appends ship live regardless of provider phase overlays."""
    daemon = _start_connect_daemon(
        server,
        tmp_path,
        project_name="phase-matrix-project",
        machine_name="shipper-e2e",
    )
    session_id = daemon["session_id"]
    transcript = daemon["transcript"]
    proc = daemon["proc"]
    log_dir = daemon["log_dir"]
    longhouse_home = daemon["longhouse_home"]

    try:
        _wait_for_startup_scan(log_dir)

        phases = ["thinking", "running", "blocked", "needs_user", "idle"]
        for index, phase in enumerate(phases):
            _write_outbox_presence(
                longhouse_home,
                session_id=session_id,
                phase=phase,
                transcript=transcript,
                index=index,
            )

            offset = transcript.stat().st_size
            with transcript.open("a") as f:
                f.write(
                    json.dumps(
                        _phase_matrix_line(session_id, phase, index),
                        separators=(",", ":"),
                    )
                    + "\n"
                )
                f.flush()
                os.fsync(f.fileno())
            os.utime(transcript, None)
            new_offset = transcript.stat().st_size

            events = _wait_for_session_events(server, session_id, min_events=index + 1)
            assert any(f"hot lane append while phase is {phase}" in (e.get("content_text") or "") for e in events), events

            _wait_for_logs_contain(log_dir, 'lane="live"', f"bytes_shipped={new_offset - offset}")
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"daemon phase matrix watcher integration failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(longhouse_home, ignore_errors=True)


def test_connect_daemon_waits_for_complete_ask_user_answer_line(server, tmp_path):
    """A partial AskUserQuestion answer append does not advance the cursor."""
    daemon = _start_connect_daemon(
        server,
        tmp_path,
        project_name="ask-user-partial-project",
        machine_name="shipper-e2e",
    )
    session_id = daemon["session_id"]
    transcript = daemon["transcript"]
    proc = daemon["proc"]
    log_dir = daemon["log_dir"]
    longhouse_home = daemon["longhouse_home"]
    initial_lines, answer_line = _ask_user_transcript_lines(session_id)

    try:
        _wait_for_startup_scan(log_dir)
        with transcript.open("a") as f:
            for line in initial_lines:
                f.write(json.dumps(line, separators=(",", ":")) + "\n")
            f.flush()
            os.fsync(f.fileno())
        os.utime(transcript, None)

        initial_bytes = transcript.stat().st_size
        _wait_for_session_events(server, session_id, min_events=2)

        answer_jsonl = json.dumps(answer_line, separators=(",", ":")) + "\n"
        split_at = len(answer_jsonl) // 2
        with transcript.open("a") as f:
            f.write(answer_jsonl[:split_at])
            f.flush()
            os.fsync(f.fileno())
        os.utime(transcript, None)

        time.sleep(0.4)
        assert len(_get_events(server, session_id)) == 2
        with transcript.open("a") as f:
            f.write(answer_jsonl[split_at:])
            f.flush()
            os.fsync(f.fileno())
        os.utime(transcript, None)

        final_bytes = transcript.stat().st_size
        events = _wait_for_session_events(server, session_id, min_events=3)
        ask_results = [
            e
            for e in events
            if e["role"] == "tool"
            and e.get("tool_call_id") == "toolu_ask_user"
            and "Use dnd-kit" in (e.get("tool_output_text") or e.get("content_text") or "")
        ]
        assert len(ask_results) == 1, events

        _wait_for_logs_contain(log_dir, 'lane="live"', f"bytes_shipped={final_bytes - initial_bytes}")
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"daemon partial AskUserQuestion watcher integration failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(longhouse_home, ignore_errors=True)


def test_connect_daemon_ships_codex_transcript_from_filesystem_watch(server, tmp_path):
    """Codex transcripts under ~/.codex/sessions use the filesystem watcher hot lane."""
    daemon = _start_connect_daemon(
        server,
        tmp_path,
        project_name="unused-claude-project",
        machine_name="shipper-e2e",
        create_codex_root=True,
    )
    session_id = daemon["session_id"]
    home = daemon["home"]
    proc = daemon["proc"]
    log_dir = daemon["log_dir"]
    longhouse_home = daemon["longhouse_home"]
    codex_sessions = home / ".codex" / "sessions" / "2026" / "01" / "10"
    codex_sessions.mkdir(parents=True)
    transcript = codex_sessions / f"rollout-2026-01-10T11-00-00-{session_id}.jsonl"
    transcript.touch()

    try:
        _wait_for_startup_scan(log_dir)
        fixture_text = (FIXTURES_DIR / CODEX_FIXTURE).read_text()
        payload = fixture_text.replace(CODEX_SESSION_ID, session_id)
        with transcript.open("a") as f:
            f.write(payload)
            f.flush()
            os.fsync(f.fileno())
        os.utime(transcript, None)

        final_bytes = transcript.stat().st_size
        events = _wait_for_session_events(server, session_id, min_events=2)
        assert [event["role"] for event in events[:2]] == ["user", "assistant"]

        _wait_for_logs_contain(log_dir, 'provider="codex"', 'lane="live"', f"bytes_shipped={final_bytes}")
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"daemon Codex watcher integration failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(longhouse_home, ignore_errors=True)


def _live_rows(server: dict[str, str], query: str, params: tuple[object, ...] = ()) -> list[sqlite3.Row]:
    """Rows from the live tables, which the Runtime Host keeps in its catalog database."""
    db_path = Path(server["db_path"])
    if not db_path.exists():
        return []
    with sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=5) as conn:
        conn.row_factory = sqlite3.Row
        return conn.execute(query, params).fetchall()


@pytest.mark.parametrize("sig", [signal.SIGTERM, signal.SIGINT], ids=["sigterm", "sigint"])
def test_connect_daemon_exits_cleanly_on_shutdown_signal(server, tmp_path, sig):
    """Pins the daemon loop's shutdown path: a signal ends the loop, the teardown
    sequence runs to its final log line, and the process exits 0."""
    daemon = _start_connect_daemon(server, tmp_path, project_name="shutdown-project", machine_name="shipper-e2e")
    proc = daemon["proc"]
    log_dir = daemon["log_dir"]
    status_path = daemon["longhouse_home"] / "agent" / "engine-status.json"
    try:
        _wait_for_log_contains(log_dir, "Daemon ready")
        # "Daemon ready" is logged before the signal handlers are installed; the
        # status file is only written from inside the loop, after them.
        deadline = time.monotonic() + 30
        while not status_path.exists() and time.monotonic() < deadline:
            time.sleep(0.1)
        assert status_path.exists(), "daemon loop never started (no engine status file)"
        os.kill(proc.pid, sig)
        try:
            returncode = proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            raise AssertionError("daemon did not exit within 20 s of the shutdown signal") from None
        assert returncode == 0
        _wait_for_logs_contain(
            log_dir,
            "Shutdown signal received, exiting gracefully",
            "Daemon shutdown complete",
            timeout=5.0,
        )
    except Exception:
        daemon_output = _terminate_process(proc) if proc.poll() is None else ""
        raise AssertionError(
            f"daemon shutdown integration failed\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(daemon["longhouse_home"], ignore_errors=True)


@pytest.mark.timeout(200)
def test_connect_daemon_timers_reach_runtime_host_and_status_file(server, tmp_path):
    """The daemon writes local status and sends a heartbeat to the Runtime Host."""
    # The test token is bound to this machine name; other tests heartbeat as it
    # too, so only rows received after this daemon starts count.
    machine_name = "shipper-e2e"

    def _max_id(table: str) -> int:
        rows = _live_rows(server, f"SELECT COALESCE(MAX(id), 0) AS m FROM {table}")
        return int(rows[0]["m"]) if rows else 0

    heartbeat_baseline = _max_id("live_heartbeat_stamps")
    daemon = _start_connect_daemon(
        server,
        tmp_path,
        project_name="timers-project",
        machine_name=machine_name,
    )
    proc = daemon["proc"]
    log_dir = daemon["log_dir"]
    status_path = daemon["longhouse_home"] / "agent" / "engine-status.json"
    try:
        _wait_for_log_contains(log_dir, "Daemon ready")

        deadline = time.monotonic() + 30
        while not status_path.exists() and time.monotonic() < deadline:
            time.sleep(0.25)
        assert status_path.exists(), f"engine status file never written at {status_path}"
        json.loads(status_path.read_text())

        heartbeat = []
        deadline = time.monotonic() + 90
        while not heartbeat and time.monotonic() < deadline:
            heartbeat = _live_rows(
                server,
                "SELECT version FROM live_heartbeat_stamps WHERE device_id = ? AND id > ? LIMIT 1",
                (machine_name, heartbeat_baseline),
            )
            if not heartbeat:
                time.sleep(1)
        assert heartbeat, f"no heartbeat from {machine_name} reached the Runtime Host within 90 s"
        assert heartbeat[0]["version"]
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"daemon timer integration failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(daemon["longhouse_home"], ignore_errors=True)


def test_a_journal_backlog_reaches_the_host_in_order_and_in_few_requests(server, tmp_path):
    """A run's terminal waits behind every event before it, so a backlog must not
    cost a round trip per event (3,400 events held a message for 20 minutes on
    2026-12-28)."""
    daemon = _start_connect_daemon(server, tmp_path, project_name="journal-project", machine_name="shipper-e2e")
    proc, log_dir = daemon["proc"], daemon["log_dir"]
    agent_dir = daemon["longhouse_home"] / "agent"
    count = 600
    try:
        _wait_for_log_contains(log_dir, "Daemon ready")
        event = {
            "runtime_key": f"codex:{daemon['session_id']}",
            "session_id": daemon["session_id"],
            "run_id": str(uuid4()),
            "provider": "codex",
            "device_id": "shipper-e2e",
            "source": "codex_app_server",
            "occurred_at": datetime.now(timezone.utc).isoformat(),
        }
        bodies = [json.dumps({**event, "kind": "delegation_signal", "dedupe_key": f"d{n}", "payload": {"n": n}}) for n in range(count - 1)]
        terminal = {"terminal_state": "run_completed", "execution_lifetime": "persistent"}
        bodies.append(json.dumps({**event, "kind": "terminal_signal", "dedupe_key": "end", "payload": terminal}))
        journal_path = agent_dir / "turn-claims" / "execution.sqlite3"
        journal_id = _wait_for_journal_id(journal_path)
        now_ms = int(time.time() * 1000)
        with sqlite3.connect(journal_path, timeout=10) as journal:
            journal.executemany(
                "INSERT INTO events(session, identity, body, created) VALUES (?, ?, ?, ?)",
                [(daemon["session_id"], str(n), body.encode(), now_ms) for n, body in enumerate(bodies)],
            )

        def states() -> dict[str, int]:
            with sqlite3.connect(journal_path, timeout=10) as journal:
                return dict(journal.execute("SELECT state, count(*) FROM events GROUP BY state").fetchall())

        deadline = time.monotonic() + 45
        while "pending" in states() and time.monotonic() < deadline:
            time.sleep(0.1)
        assert states() == {"applied": count}

        receipts = _live_rows(
            server,
            "SELECT seq, disposition FROM execution_receipts WHERE journal_id = ? ORDER BY CAST(commit_seq AS INTEGER)",
            (journal_id,),
        )
        assert [row["disposition"] for row in receipts] == ["applied"] * count
        seqs = [row["seq"] for row in receipts]
        assert seqs == sorted(set(seqs)), "the host applied each event once, in the order it was recorded"
        with sqlite3.connect(journal_path, timeout=10) as journal:
            # A request's receipts are recorded together, with one time.
            requests_sent = journal.execute("SELECT count(DISTINCT retry) FROM events").fetchone()[0]
        assert requests_sent < 10, f"{count} events took {requests_sent} requests"
    except Exception as exc:
        daemon_output = _terminate_process(proc)
        raise AssertionError(
            f"journal backlog failed: {type(exc).__name__}: {exc}\n{daemon_output}\n{_read_engine_logs(log_dir)}{_server_output_detail(server)}"
        ) from None
    finally:
        if proc.poll() is None:
            _terminate_process(proc)
        shutil.rmtree(daemon["longhouse_home"], ignore_errors=True)


class TestClaudeShipping:
    def test_session_appears_in_db(self, server, tmp_path):
        summary = _ship(CLAUDE_FIXTURE, server, "claude", tmp_path / "engine.db")
        assert summary.get("protocol") == "storage-v2", summary
        assert summary["events_shipped"] == 2, summary
        session = _get_session(server, CLAUDE_SESSION_ID)
        assert session is not None, "Claude session not found after shipping"
        assert session["provider"] == "claude"
        assert session["id"] == CLAUDE_SESSION_ID

    def test_events_ingested(self, server, tmp_path):
        events = _get_events(server, CLAUDE_SESSION_ID)
        assert len(events) == 2, f"Expected exactly 2 events, got {len(events)}"

    def test_event_roles_and_content(self, server, tmp_path):
        events = _get_events(server, CLAUDE_SESSION_ID)
        roles = [e["role"] for e in events]
        assert roles == ["user", "assistant"], f"Expected [user, assistant], got {roles}"
        user_content = events[0].get("content_text", "")
        assert "agent" in user_content.lower() or "mcp" in user_content.lower(), f"Unexpected user content: {user_content!r}"
        assistant_content = events[1].get("content_text", "")
        assert assistant_content, "Assistant event must have non-empty content_text"

    def test_timestamps_are_monotonic(self, server, tmp_path):
        events = _get_events(server, CLAUDE_SESSION_ID)
        timestamps = [e.get("timestamp") for e in events if e.get("timestamp")]
        assert timestamps == sorted(timestamps), f"Event timestamps not monotonically increasing: {timestamps}"

    def test_session_metadata(self, server, tmp_path):
        # The engine no longer ships ended_at, and ingest no longer seeds it from the
        # last-event timestamp. last_activity_at is the canonical recency
        # field now; ended_at is null until a real terminal_signal lands.
        session = _get_session(server, CLAUDE_SESSION_ID)
        assert session["started_at"] is not None, "started_at must be set"
        assert session["last_activity_at"] is not None, "last_activity_at must be set"
        assert session["user_messages"] >= 1
        assert session["assistant_messages"] >= 1

    def test_reship_is_idempotent(self, server, tmp_path):
        events_before = _get_events(server, CLAUDE_SESSION_ID)
        _ship(CLAUDE_FIXTURE, server, "claude", tmp_path / "engine2.db")
        events_after = _get_events(server, CLAUDE_SESSION_ID)
        assert len(events_after) == len(events_before), f"Re-ship created duplicates: {len(events_before)} → {len(events_after)}"


class TestClaudeNonTextToolResults:
    def test_tool_results_are_persisted_for_non_text_payloads(self, server, tmp_path):
        _ship(CLAUDE_NON_TEXT_TOOL_RESULTS_FIXTURE, server, "claude", tmp_path / "engine.db")
        session = _get_session(server, CLAUDE_NON_TEXT_TOOL_RESULTS_SESSION_ID)
        assert session is not None, "Claude non-text tool-results session not found after shipping"
        assert session["provider"] == "claude"

        events = _get_events(server, CLAUDE_NON_TEXT_TOOL_RESULTS_SESSION_ID)
        assert len(events) == 4, f"Expected exactly 4 events, got {len(events)}"

        results = [e for e in events if e["role"] == "tool"]
        assert len(results) == 2, f"Expected 2 tool result events, got {len(results)}"

        outputs = {e["tool_call_id"]: e.get("tool_output_text") for e in results}
        assert outputs["toolu_bdrk_01IMG"] == "[image result]"
        assert outputs["toolu_bdrk_01REF"] == "[tool references: TaskCreate, TaskUpdate, TaskList]"

    def test_tool_call_id_pairing_survives_non_text_payloads(self, server, tmp_path):
        events = _get_events(server, CLAUDE_NON_TEXT_TOOL_RESULTS_SESSION_ID)
        assistants = [e for e in events if e["role"] == "assistant" and e.get("tool_name")]
        tools = [e for e in events if e["role"] == "tool"]

        assistant_ids = {e.get("tool_call_id") for e in assistants if e.get("tool_call_id")}
        tool_ids = {e.get("tool_call_id") for e in tools if e.get("tool_call_id")}

        assert assistant_ids == {"toolu_bdrk_01IMG", "toolu_bdrk_01REF"}
        assert tool_ids == assistant_ids

    def test_reship_is_idempotent(self, server, tmp_path):
        events_before = _get_events(server, CLAUDE_NON_TEXT_TOOL_RESULTS_SESSION_ID)
        _ship(CLAUDE_NON_TEXT_TOOL_RESULTS_FIXTURE, server, "claude", tmp_path / "engine2.db")
        events_after = _get_events(server, CLAUDE_NON_TEXT_TOOL_RESULTS_SESSION_ID)
        assert len(events_after) == len(events_before), f"Re-ship created duplicates: {len(events_before)} → {len(events_after)}"


# ---------------------------------------------------------------------------
# Gemini tests
# ---------------------------------------------------------------------------


class TestGeminiShipping:
    def test_session_appears_in_db(self, server, tmp_path):
        _ship(ANTIGRAVITY_LEGACY_FIXTURE, server, "antigravity", tmp_path / "engine.db")
        session = _get_session(server, ANTIGRAVITY_LEGACY_SESSION_ID)
        assert session is not None, "Gemini session not found after shipping"
        assert session["provider"] == "antigravity"

    def test_events_ingested(self, server, tmp_path):
        events = _get_events(server, ANTIGRAVITY_LEGACY_SESSION_ID)
        assert len(events) == 2, f"Expected exactly 2 events, got {len(events)}"

    def test_event_roles_and_content(self, server, tmp_path):
        events = _get_events(server, ANTIGRAVITY_LEGACY_SESSION_ID)
        roles = [e["role"] for e in events]
        assert roles == ["user", "assistant"], f"Expected [user, assistant], got {roles}"
        # User message asks to reply with "gemini ok"
        user_content = events[0].get("content_text", "")
        assert "gemini ok" in user_content.lower(), f"Expected 'gemini ok' in user content, got: {user_content!r}"
        # Assistant replied with exactly "gemini ok"
        assistant_content = events[1].get("content_text", "")
        assert assistant_content.strip() == "gemini ok", f"Expected assistant content 'gemini ok', got: {assistant_content!r}"

    def test_timestamps_are_monotonic(self, server, tmp_path):
        events = _get_events(server, ANTIGRAVITY_LEGACY_SESSION_ID)
        timestamps = [e.get("timestamp") for e in events if e.get("timestamp")]
        assert timestamps == sorted(timestamps)

    def test_session_metadata(self, server, tmp_path):
        # Phase 4: last_activity_at replaces ended_at as the "saw activity"
        # field; ended_at only gets set on a real terminal_signal.
        session = _get_session(server, ANTIGRAVITY_LEGACY_SESSION_ID)
        assert session["started_at"] is not None
        assert session["last_activity_at"] is not None

    def test_reship_is_idempotent(self, server, tmp_path):
        events_before = _get_events(server, ANTIGRAVITY_LEGACY_SESSION_ID)
        _ship(ANTIGRAVITY_LEGACY_FIXTURE, server, "antigravity", tmp_path / "engine2.db")
        events_after = _get_events(server, ANTIGRAVITY_LEGACY_SESSION_ID)
        assert len(events_after) == len(events_before), f"Re-ship created duplicates: {len(events_before)} → {len(events_after)}"


# ---------------------------------------------------------------------------
# Gemini schema-drift tests (object content field)
# ---------------------------------------------------------------------------


class TestGeminiSchemaDrift:
    """Verify graceful degradation when Gemini uses object-typed content.

    The parser must not drop the entire session just because one message
    has an unexpected content format.  Valid string-content messages must
    still be shipped.
    """

    def test_partial_session_shipped_despite_object_content(self, server, tmp_path):
        """String-content messages survive even when one uses object content."""
        _ship(ANTIGRAVITY_LEGACY_DRIFT_FIXTURE, server, "antigravity", tmp_path / "engine.db")
        session = _get_session(server, ANTIGRAVITY_LEGACY_DRIFT_SESSION_ID)
        assert session is not None, "Schema-drift session not found. The parser may have dropped the entire session."

    def test_string_content_messages_preserved(self, server, tmp_path):
        events = _get_events(server, ANTIGRAVITY_LEGACY_DRIFT_SESSION_ID)
        # Fixture has 4 messages: user(str), gemini(obj), user(str), gemini(str)
        # At minimum the 3 string-content messages must survive
        assert len(events) >= 3, (
            f"Expected ≥3 events from drift fixture (string-content messages preserved), "
            f"got {len(events)}.  Object content in one message must not drop others."
        )

    def test_exact_content_of_string_messages(self, server, tmp_path):
        events = _get_events(server, ANTIGRAVITY_LEGACY_DRIFT_SESSION_ID)
        user_contents = [e.get("content_text", "") for e in events if e["role"] == "user"]
        assert any("valid string message" in c for c in user_contents), (
            f"Expected 'valid string message' in user events. Got: {user_contents}"
        )
        assert any("follow-up after object content" in c for c in user_contents), (
            f"Expected follow-up message preserved. Got: {user_contents}"
        )

    def test_reship_is_idempotent(self, server, tmp_path):
        events_before = _get_events(server, ANTIGRAVITY_LEGACY_DRIFT_SESSION_ID)
        _ship(ANTIGRAVITY_LEGACY_DRIFT_FIXTURE, server, "antigravity", tmp_path / "engine2.db")
        events_after = _get_events(server, ANTIGRAVITY_LEGACY_DRIFT_SESSION_ID)
        assert len(events_after) == len(events_before)


# ---------------------------------------------------------------------------
# Gemini tool-results tests (tool_call_id pairing + tool outputs)
# ---------------------------------------------------------------------------


class TestGeminiToolResults:
    def test_session_appears_in_db(self, server, tmp_path):
        _ship(ANTIGRAVITY_LEGACY_TOOL_RESULTS_FIXTURE, server, "antigravity", tmp_path / "engine.db")
        session = _get_session(server, ANTIGRAVITY_LEGACY_TOOL_RESULTS_SESSION_ID)
        assert session is not None, "Gemini tool-results session not found after shipping"
        assert session["provider"] == "antigravity"

    def test_tool_calls_and_results_are_ingested(self, server, tmp_path):
        events = _get_events(server, ANTIGRAVITY_LEGACY_TOOL_RESULTS_SESSION_ID)
        # user + assistant text + 2 assistant tool calls + 2 tool result events
        assert len(events) == 6, f"Expected exactly 6 events, got {len(events)}"

        tool_results = [e for e in events if e["role"] == "tool"]
        assert len(tool_results) == 2, f"Expected 2 Gemini tool result events, got {len(tool_results)}"
        outputs = [e.get("tool_output_text", "") for e in tool_results]
        assert any("README content" in output for output in outputs), f"Expected README output in tool results. Got: {outputs}"
        assert any("cancelled" in output.lower() for output in outputs), f"Expected cancelled/error output in tool results. Got: {outputs}"

    def test_tool_call_id_pairing(self, server, tmp_path):
        events = _get_events(server, ANTIGRAVITY_LEGACY_TOOL_RESULTS_SESSION_ID)
        assistants = [e for e in events if e["role"] == "assistant" and e.get("tool_name")]
        tools = [e for e in events if e["role"] == "tool"]

        assistant_ids = {e.get("tool_call_id") for e in assistants if e.get("tool_call_id")}
        tool_ids = {e.get("tool_call_id") for e in tools if e.get("tool_call_id")}

        assert assistant_ids == {"tc-read", "tc-write"}
        assert tool_ids == {"tc-read", "tc-write"}
        assert assistant_ids == tool_ids, "Gemini tool call/result IDs must align"

    def test_reship_is_idempotent(self, server, tmp_path):
        events_before = _get_events(server, ANTIGRAVITY_LEGACY_TOOL_RESULTS_SESSION_ID)
        _ship(ANTIGRAVITY_LEGACY_TOOL_RESULTS_FIXTURE, server, "antigravity", tmp_path / "engine2.db")
        events_after = _get_events(server, ANTIGRAVITY_LEGACY_TOOL_RESULTS_SESSION_ID)
        assert len(events_after) == len(events_before), f"Re-ship created duplicates: {len(events_before)} → {len(events_after)}"


# ---------------------------------------------------------------------------
# Codex tests
# ---------------------------------------------------------------------------


class TestCodexShipping:
    def test_session_appears_in_db(self, server, tmp_path):
        _ship(CODEX_FIXTURE, server, "codex", tmp_path / "engine.db")
        session = _get_session(server, CODEX_SESSION_ID)
        assert session is not None, "Codex session not found after shipping"
        assert session["provider"] == "codex"

    def test_events_ingested(self, server, tmp_path):
        events = _get_events(server, CODEX_SESSION_ID)
        assert len(events) == 2, f"Expected exactly 2 events, got {len(events)}"

    def test_event_roles_and_content(self, server, tmp_path):
        events = _get_events(server, CODEX_SESSION_ID)
        roles = [e["role"] for e in events]
        assert roles == ["user", "assistant"], f"Expected [user, assistant], got {roles}"
        user_content = events[0].get("content_text", "")
        assert "1+1" in user_content, f"Expected '1+1' in user content, got: {user_content!r}"
        assistant_content = events[1].get("content_text", "")
        assert "2" in assistant_content, f"Expected '2' in assistant response, got: {assistant_content!r}"

    def test_timestamps_are_monotonic(self, server, tmp_path):
        events = _get_events(server, CODEX_SESSION_ID)
        timestamps = [e.get("timestamp") for e in events if e.get("timestamp")]
        assert timestamps == sorted(timestamps)

    def test_reship_is_idempotent(self, server, tmp_path):
        events_before = _get_events(server, CODEX_SESSION_ID)
        _ship(CODEX_FIXTURE, server, "codex", tmp_path / "engine2.db")
        events_after = _get_events(server, CODEX_SESSION_ID)
        assert len(events_after) == len(events_before), f"Re-ship created duplicates: {len(events_before)} → {len(events_after)}"


# ---------------------------------------------------------------------------
# OpenCode SQLite tests
# ---------------------------------------------------------------------------


class TestOpenCodeSQLiteShipping:
    def test_session_appears_in_db(self, server, tmp_path):
        _ship_opencode_sqlite(server, tmp_path, tmp_path / "engine.db")
        session = _get_session(server, OPENCODE_SESSION_ID)
        assert session is not None, "OpenCode SQLite session not found after shipping"
        assert session["provider"] == "opencode"
        assert session["id"] == OPENCODE_SESSION_ID

    def test_events_ingested(self, server, tmp_path):
        events = _get_events(server, OPENCODE_SESSION_ID)
        assert len(events) == 6, f"Expected exactly 6 events, got {len(events)}"

    def test_event_roles_and_content(self, server, tmp_path):
        events = _get_events(server, OPENCODE_SESSION_ID)
        roles = [event["role"] for event in events]
        assert roles == ["user", "user", "assistant", "tool", "assistant", "assistant"]
        contents = [event.get("content_text") or event.get("tool_output_text") or "" for event in events]
        assert "hello from opencode e2e" in contents
        assert "Attached file: [Image 1] (clipboard, image/png)" in contents
        assert "/tmp/opencode-work\n" in contents
        assert "Patch: /tmp/opencode-work/a.txt, /tmp/opencode-work/b.txt" in contents
        assert "opencode e2e done" in contents

    def test_raw_evidence_preserves_native_provider_session_id(self, server, tmp_path):
        response = requests.get(
            f"{_server_url(server)}/api/agents/storage/v2/sessions/{OPENCODE_SESSION_ID}/raw",
            headers={"X-Agents-Token": _server_token(server)},
            timeout=5,
        )
        response.raise_for_status()
        raw_records = b"".join(base64.b64decode(record["data_b64"]) for record in response.json()["records"])
        assert OPENCODE_PROVIDER_SESSION_ID.encode() in raw_records

    def test_reship_is_idempotent(self, server, tmp_path):
        events_before = _get_events(server, OPENCODE_SESSION_ID)
        _ship_opencode_sqlite(server, tmp_path, tmp_path / "engine2.db")
        events_after = _get_events(server, OPENCODE_SESSION_ID)
        assert len(events_after) == len(events_before), f"Re-ship created duplicates: {len(events_before)} → {len(events_after)}"


@pytest.mark.parametrize(
    ("fixture", "provider", "session_id"),
    [
        (CLAUDE_FIXTURE, "claude", CLAUDE_SESSION_ID),
        (ANTIGRAVITY_LEGACY_FIXTURE, "antigravity", ANTIGRAVITY_LEGACY_SESSION_ID),
        (CODEX_FIXTURE, "codex", CODEX_SESSION_ID),
    ],
)
def test_storage_v2_raw_objects_preserve_source_bytes(
    server,
    tmp_path,
    fixture: str,
    provider: str,
    session_id: str,
):
    """Full shipper path preserves exact source bytes in immutable raw objects."""

    _ship(fixture, server, provider, tmp_path / f"{provider}-storage.db")

    cursor = None
    records: list[bytes] = []
    while True:
        params = {"cursor": cursor} if cursor else None
        response = requests.get(
            f"{_server_url(server)}/api/agents/storage/v2/sessions/{session_id}/raw",
            params=params,
            headers={"X-Agents-Token": _server_token(server)},
            timeout=5,
        )
        response.raise_for_status()
        payload = response.json()
        assert payload["v"] == 2
        records.extend(base64.b64decode(record["data_b64"]) for record in payload["records"])
        cursor = payload.get("next_cursor")
        if not payload.get("has_more"):
            break
    assert b"".join(records) == (FIXTURES_DIR / fixture).read_bytes()


@pytest.mark.parametrize(
    ("fixture", "provider", "session_id"),
    [
        (CLAUDE_FIXTURE, "claude", CLAUDE_SESSION_ID),
        (ANTIGRAVITY_LEGACY_FIXTURE, "antigravity", ANTIGRAVITY_LEGACY_SESSION_ID),
        (CODEX_FIXTURE, "codex", CODEX_SESSION_ID),
    ],
)
def test_export_roundtrip_matches_original_fixture_bytes(server, tmp_path, fixture: str, provider: str, session_id: str):
    """The exact shipped transcript must remain exportable after compressed ingest."""

    _ship(fixture, server, provider, tmp_path / f"{provider}-export.db")

    exported = _export_session(server, session_id)
    expected = (FIXTURES_DIR / fixture).read_bytes()
    assert exported == expected


# ---------------------------------------------------------------------------
# Launch-tier providers without a bespoke fixture above (engine-compat)
# ---------------------------------------------------------------------------

GOLDEN_DIR = REPO_ROOT / "engine" / "tests" / "fixtures" / "golden"
# Launch-tier providers shipped by the classes above, by their own fixtures.
SHIPPED_ABOVE = {"claude", "codex", "opencode", "antigravity"}
# Launch-tier providers shipped from the engine's golden transcripts: the fixture, and the
# text its assistant reply must be served with.
GOLDEN_SHIPPED = {
    "cursor": ("items.jsonl", "Listing them."),
    "pi": ("native.jsonl", "I will inspect it"),
    "omp": ("basic.jsonl", "OMP_GOLDEN"),
}
# Where each provider keeps its transcripts under HOME; the engine ships only files it recognizes as sessions.
GOLDEN_HOME_PATH = {
    "cursor": ".cursor/projects/workspace/agent-transcripts/{id}/{id}.jsonl",
    "pi": ".pi/agent/sessions/--work--/{id}.jsonl",
    "omp": ".omp/agent/sessions/{id}.jsonl",
}


def _launch_tier_providers() -> set[str]:
    import yaml

    contract = yaml.safe_load((REPO_ROOT / "schemas" / "managed_providers.yml").read_text(encoding="utf-8"))
    return {entry["provider"] for entry in contract["providers"] if entry.get("support_tier") == "launch"}


def test_every_launch_tier_provider_has_a_shipping_fixture():
    """A provider promoted to launch tier must come with a transcript the engine-compat smoke ships."""

    assert _launch_tier_providers() == SHIPPED_ABOVE | set(GOLDEN_SHIPPED)


@pytest.mark.parametrize("provider", sorted(GOLDEN_SHIPPED))
def test_golden_transcript_ships_and_is_served(server, tmp_path, provider: str):
    home = tmp_path / "home"
    transcript = home / GOLDEN_HOME_PATH[provider].format(id=uuid4())
    transcript.parent.mkdir(parents=True)
    fixture, marker = GOLDEN_SHIPPED[provider]
    shutil.copyfile(GOLDEN_DIR / provider / fixture, transcript)
    for attempt in range(5):
        result = subprocess.run(
            [
                str(ENGINE_BIN),
                "ship",
                "--file",
                str(transcript),
                "--url",
                _server_url(server),
                "--token",
                _server_token(server),
                "--provider",
                provider,
                "--db",
                str(tmp_path / "engine.db"),
                "--machine-name",
                "shipper-e2e",
                "--json",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            env={**os.environ, "HOME": str(home), "LONGHOUSE_HOME": str(home / ".longhouse")},
        )
        if result.returncode == 0 or "503 Service Unavailable" not in result.stderr:
            break
        time.sleep(2.0 * (attempt + 1))
    assert result.returncode == 0, f"{provider}: engine exited {result.returncode}\n{result.stdout}\n{result.stderr}"
    if provider == "cursor":
        # Cursor's agent-transcripts JSONL is raw evidence only: the served transcript comes from store.db, which
        # the fixtures cannot stage. The released engine's batch must still be accepted and kept byte for byte.
        assert _export_session(server, transcript.stem) == transcript.read_bytes()
        return
    response = requests.get(
        f"{_server_url(server)}/api/agents/sessions",
        params={"provider": provider, "include_test": "true", "hide_autonomous": "false", "days_back": "3650"},
        headers={"X-Agents-Token": _server_token(server)},
        timeout=10,
    )
    response.raise_for_status()
    sessions = response.json()["sessions"]
    assert len(sessions) == 1, f"{provider}: expected one served session, got {sessions}; engine said {result.stdout}"
    events = _get_events(server, sessions[0]["id"])
    assert marker in json.dumps(events), f"{provider}: the reply is not served: {events}"
