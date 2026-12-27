"""End-to-end flock test: real `longhouse-engine codex-bridge run` must bail
if another process already holds the bridge sidecar lock.

This exercises the PID-reuse-immune liveness primitive by booting the real
engine binary and observing its behavior.

`make test-shipper-e2e` builds the engine and runs this. In tests_lite, whose guest has no engine, it skipped on
every CI run while the fault matrix (F06) named it as proof.
"""

from __future__ import annotations

import contextlib
import fcntl
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest
from cryptography.fernet import Fernet

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())


REPO_ROOT = Path(__file__).resolve().parents[3]


def _engine_bin() -> str:
    explicit = os.environ.get("LONGHOUSE_ENGINE_BIN")
    if explicit:
        return explicit
    return subprocess.run(
        [
            sys.executable,
            str(REPO_ROOT / "scripts/build/cargo.py"),
            "artifact",
            "--profile",
            os.environ.get("CARGO_PROFILE", "release"),
            "--bin",
            "longhouse-engine",
        ],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()


ENGINE_BIN = _engine_bin()
SESSION_ID = "bbbb1111-2222-4333-8444-555566667777"


pytestmark = pytest.mark.integration


def _lock_path(state_file: Path) -> Path:
    return state_file.with_suffix(".lock")


def _acquire(lock_path: Path) -> int:
    fd = os.open(str(lock_path), os.O_RDWR | os.O_CREAT, 0o644)
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    return fd


def test_second_bridge_bails_when_lock_is_held(tmp_path: Path) -> None:
    state_file = tmp_path / f"{SESSION_ID}.json"
    log_file = tmp_path / f"{SESSION_ID}.log"
    lock_path = _lock_path(state_file)

    # Pre-acquire the sidecar lock to simulate a live bridge daemon.
    held_fd = _acquire(lock_path)

    try:
        # Run the engine daemon; it must bail on lock contention before
        # attempting anything involving the codex binary.
        result = subprocess.run(
            [
                ENGINE_BIN,
                "codex-bridge",
                "run",
                "--session-id",
                SESSION_ID,
                "--cwd",
                str(tmp_path),
                "--url",
                "http://127.0.0.1:0",
                "--codex-bin",
                "/nonexistent/codex",  # must not be reached
                "--state-file",
                str(state_file),
                "--log-file",
                str(log_file),
            ],
            capture_output=True,
            text=True,
            env={**os.environ, "LONGHOUSE_CODEX_BRIDGE_TOKEN": "test-token"},
            timeout=15,
        )
    finally:
        os.close(held_fd)

    assert result.returncode != 0, f"engine unexpectedly succeeded while lock was held:\nstdout={result.stdout}\nstderr={result.stderr}"
    combined = (result.stderr or "") + (result.stdout or "")
    assert "another codex bridge already owns lock" in combined, "expected lock-contention error but got:\n" + combined


def test_engine_acquires_lock_then_releases_on_sigkill(tmp_path: Path) -> None:
    """Engine holds the lock for its process lifetime; SIGKILL frees it."""
    state_file = tmp_path / f"{SESSION_ID}-sigkill.json"
    log_file = tmp_path / f"{SESSION_ID}-sigkill.log"
    lock_path = _lock_path(state_file)

    # A Codex that starts and never answers keeps the engine in its startup, after it has taken the lock.
    codex = tmp_path / "codex"
    codex.write_text("#!/bin/sh\nexec sleep 30\n")
    codex.chmod(0o755)
    proc = subprocess.Popen(
        [
            ENGINE_BIN,
            "codex-bridge",
            "run",
            "--session-id",
            SESSION_ID,
            "--cwd",
            str(tmp_path),
            "--url",
            "http://127.0.0.1:0",
            "--codex-bin",
            str(codex),
            "--state-file",
            str(state_file),
            "--log-file",
            str(log_file),
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env={**os.environ, "LONGHOUSE_CODEX_BRIDGE_TOKEN": "test-token"},
        start_new_session=True,
    )

    try:
        # Wait for the engine to create the lock file and acquire it.
        deadline = time.time() + 5.0
        lock_held = False
        while time.time() < deadline:
            if proc.poll() is not None:
                break
            if lock_path.exists():
                probe_fd = os.open(str(lock_path), os.O_RDWR)
                try:
                    try:
                        fcntl.flock(probe_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        # Acquired -> engine doesn't hold it yet; retry.
                        fcntl.flock(probe_fd, fcntl.LOCK_UN)
                    except BlockingIOError:
                        lock_held = True
                        break
                finally:
                    os.close(probe_fd)
            time.sleep(0.05)

        if not lock_held:
            proc.kill()
            out, err = proc.communicate(timeout=5)
            pytest.fail(f"the engine never held the bridge lock (exit {proc.returncode}): {(out + err).decode()[-2000:]}")
        proc.kill()
        proc.wait(timeout=5)

        # The kernel releases the lock with the process.
        deadline = time.time() + 3.0
        released = False
        while not released and time.time() < deadline:
            probe_fd = os.open(str(lock_path), os.O_RDWR)
            try:
                fcntl.flock(probe_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                released = True
            except BlockingIOError:
                time.sleep(0.05)
            finally:
                os.close(probe_fd)
        assert released, "kernel did not release flock after SIGKILL"
    finally:
        with contextlib.suppress(ProcessLookupError):
            os.killpg(proc.pid, signal.SIGKILL)  # the engine, if it is still up, and the Codex it started
        proc.wait(timeout=5)
