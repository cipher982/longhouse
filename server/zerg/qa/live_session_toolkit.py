"""Shared live-session toolkit for provider qualification producers.

What the live producers share: an isolated provider home, a PTY session, a transcript shipper, the waits
that decide when a real turn has finished, and the secret-scan/redaction rules
that keep evidence publishable.

Names siblings depend on are public. The private ones are internal mechanics of
this module.
"""

from __future__ import annotations

import argparse
import errno
import functools
import hashlib
import http
import http.client
import json
import os
import pty
import pwd
import re
import signal
import sqlite3
import subprocess
import tempfile
import termios
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from zerg.qa.live_kit import HOSTED_TARGET_ENV as HOSTED_TARGET_ENV
from zerg.qa.live_kit import RUNTIME_AGENTS_TOKEN_ENV as RUNTIME_AGENTS_TOKEN_ENV
from zerg.qa.live_kit import RUNTIME_API_URL_ENV as RUNTIME_API_URL_ENV
from zerg.qa.live_kit import RUNTIME_HOST_USER_AGENT as _RUNTIME_HOST_USER_AGENT
from zerg.qa.live_kit import group_dead as _process_group_dead
from zerg.qa.live_kit import pid_dead as _pid_dead
from zerg.qa.live_kit import poll
from zerg.qa.live_kit import require_disposable_runtime as require_disposable_runtime
from zerg.qa.live_kit import runtime_host_json
from zerg.qa.producer_shell import write_json
from zerg.qa.provider_artifacts import now
from zerg.qa.provider_sqlite import open_readonly
from zerg.qa.pty_reader import OwnedPtyReader

QUALIFICATION_SANDBOX_ENV = "LONGHOUSE_QUALIFICATION_SANDBOX"


QUALIFICATION_HOME_ENV = "LONGHOUSE_QUALIFICATION_HOME"


QUALIFICATION_SANDBOX_PROFILE = "provider-qualification-bwrap-v3"
# `make prove` on its disposable proof host: no bwrap, a fresh HOME in the run's own scratch (scripts/ops/prove.py).
PROVE_SCRATCH_SANDBOX_PROFILE = "longhouse-prove-scratch-v1"


def new_qualification_isolation_root(prefix: str) -> Path:
    """Create unique runtime state under the sandbox's short visible alias."""

    qualification_home = os.environ.get(QUALIFICATION_HOME_ENV, "").strip()
    if qualification_home:
        return Path(tempfile.mkdtemp(prefix=f"lh-{prefix}-", dir=qualification_home))
    return Path(tempfile.mkdtemp(prefix=f"longhouse-{prefix}-", dir="/tmp"))


_ANSI_CONTROL_RE = re.compile(r"\x1b(?:\][^\x07]*(?:\x07|\x1b\\)|\[[0-?]*[ -/]*[@-~]|[@-_]|.)")


_EVIDENCE_SECRET_KEY_RE = re.compile(r"(?:^|_)(?:token|secret|password|api_key|access_key|authorization)$")


_TRANSCRIPT_SHIP_MAX_ATTEMPTS = 3


_STORAGE_LANE_BUSY_MAX_SLEEP_SECS = 10.0


_STORAGE_LANE_BUSY_RE = re.compile(r"storage-v2 repair lane busy; retry after (?P<milliseconds>\d+)ms")


_HTTP_STATUS_ERROR_RE = re.compile(r"HTTP status [^\r\n]*\((?P<status>[45]\d{2}) [^)]+\)")


_TRANSCRIPT_CAPABILITY_RETRY_SLEEP_SECS = 1.0
_RETIREMENT_HTTP_ERROR_RE = re.compile(r" returned HTTP (?P<status>[45]\d{2})")
_RETIREMENT_TRANSIENT_HTTP_STATUSES = frozenset({429, 500, 502, 503, 504})
_RETIREMENT_ACTION_MAX_ATTEMPTS = 4
_RETIREMENT_ACTION_RETRY_SLEEP_SECS = 0.5
_RETIREMENT_INVENTORY_MAX_ATTEMPTS = 4
_RETIREMENT_INVENTORY_RETRY_SLEEP_SECS = 0.5


def _retirement_http_status(error: RuntimeError) -> int | None:
    match = _RETIREMENT_HTTP_ERROR_RE.search(str(error))
    return int(match.group("status")) if match is not None else None


def _retirement_inventory_request(
    request: Any,
    path: str,
    *,
    retry_count: int,
    transient_errors: list[str],
) -> tuple[dict[str, Any], int]:
    attempts = 0
    while True:
        try:
            return request("GET", path), retry_count
        except RuntimeError as exc:
            status = _retirement_http_status(exc)
            if status not in _RETIREMENT_TRANSIENT_HTTP_STATUSES or attempts + 1 >= _RETIREMENT_INVENTORY_MAX_ATTEMPTS:
                raise
            attempts += 1
            retry_count += 1
            transient_errors.append(f"HTTP {status}")
            time.sleep(min(2.0, _RETIREMENT_INVENTORY_RETRY_SLEEP_SECS * (2 ** (attempts - 1))))


def _retirement_action_request(
    request: Any,
    method: str,
    path: str,
    payload: dict[str, object],
    *,
    retry_count: int,
    transient_errors: list[str],
) -> tuple[dict[str, Any], int]:
    attempts = 0
    while True:
        try:
            return request(method, path, payload), retry_count
        except RuntimeError as exc:
            status = _retirement_http_status(exc)
            if status not in _RETIREMENT_TRANSIENT_HTTP_STATUSES or attempts + 1 >= _RETIREMENT_ACTION_MAX_ATTEMPTS:
                raise
            attempts += 1
            retry_count += 1
            transient_errors.append(f"HTTP {status}")
            time.sleep(min(2.0, _RETIREMENT_ACTION_RETRY_SLEEP_SECS * (2 ** (attempts - 1))))


_SAFE_DIAGNOSTIC_DETAIL_RE = re.compile(r"^[a-z0-9][a-z0-9_.:+-]{0,127}$")


_MAX_RETAINED_TERMINAL_BYTES = 64 * 1024
# The .tty stream records all bytes; artifact retention is capped at finalization.
_MAX_PENDING_PTY_BUFFER_BYTES = _MAX_RETAINED_TERMINAL_BYTES

_PTY_TEARDOWN_LOCK_TIMEOUT_SECONDS = 1.0


def qualification_secrets(environment: dict[str, str], agents_token: str) -> tuple[str, ...]:
    """Return every credential value that must not survive in evidence."""

    names = (
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CODEX_API_KEY",
        "CURSOR_API_KEY",
        "GEMINI_API_KEY",
        "OPENAI_API_KEY",
        "OPENROUTER_API_KEY",
        "PI_OPENROUTER_API_KEY",
        "OMP_OPENROUTER_API_KEY",
        "PROVIDER_FACTORY_PUBLISH_TOKEN",
        "PROVIDER_FACTORY_TRIAGE_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
    )
    return tuple(dict.fromkeys(value for value in (agents_token, *(environment.get(name, "") for name in names)) if value))


def retire_qualification_session(
    api_url: str,
    token: str,
    session_id: str,
    *,
    provider: str,
    project: str | None = None,
    timeout: float = 15,
) -> dict[str, Any]:
    """Archive and hide a QA session, then prove it left the served inventory."""

    base = api_url.rstrip("/")

    def request(method: str, path: str, payload: dict[str, object] | None = None) -> dict[str, Any]:
        body = json.dumps(payload).encode("utf-8") if payload is not None else None
        http_request = urllib.request.Request(
            f"{base}{path}",
            data=body,
            method=method,
            headers={
                "X-Agents-Token": token,
                "Content-Type": "application/json",
                "User-Agent": _RUNTIME_HOST_USER_AGENT,
            },
        )
        try:
            with urllib.request.urlopen(http_request, timeout=timeout) as response:
                value = json.loads(response.read())
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", "replace")[:500]
            raise RuntimeError(f"{method} {path} returned HTTP {exc.code}: {detail}") from exc
        if not isinstance(value, dict):
            raise RuntimeError(f"{method} {path} returned a non-object response")
        return value

    receipt: dict[str, Any] = {
        "status": "fail",
        "session_id": session_id,
        "hidden": False,
        "archived": False,
        "present_in_served_inventory": None,
        "retirement_action_retry_count": 0,
        "retirement_action_transient_errors": [],
        "served_inventory_retry_count": 0,
        "served_inventory_transient_errors": [],
    }
    action_retry_count = 0
    action_transient_errors: list[str] = []
    try:
        hidden, action_retry_count = _retirement_action_request(
            request,
            "PATCH",
            f"/api/agents/sessions/{session_id}/preferences",
            {"hidden": True},
            retry_count=action_retry_count,
            transient_errors=action_transient_errors,
        )
        limit = 100
        offset = 0
        present = False
        total: int | None = None
        inventory_retry_count = 0
        inventory_transient_errors: list[str] = []
        while True:
            query = {
                "provider": provider,
                "include_test": "true",
                "hide_autonomous": "false",
                "days_back": "90",
                "limit": str(limit),
                "offset": str(offset),
            }
            if project:
                query["project"] = project
            inventory, inventory_retry_count = _retirement_inventory_request(
                request,
                f"/api/agents/sessions?{urllib.parse.urlencode(query)}",
                retry_count=inventory_retry_count,
                transient_errors=inventory_transient_errors,
            )
            sessions = inventory.get("sessions")
            if not isinstance(sessions, list):
                raise RuntimeError("served session inventory has no valid sessions list")
            inventory_total = inventory.get("total")
            if type(inventory_total) is not int or inventory_total < 0:
                raise RuntimeError("served session inventory has no valid total")
            if total is None:
                total = inventory_total
            elif inventory_total != total:
                raise RuntimeError("served session inventory total changed during retirement verification")
            present = present or any(isinstance(item, dict) and str(item.get("id") or "") == session_id for item in sessions)
            offset += len(sessions)
            if offset >= total:
                break
            if not sessions:
                raise RuntimeError("served session inventory pagination ended early")
        receipt.update(
            {
                "hidden": hidden.get("hidden") is True,
                "archived": hidden.get("hidden") is True,
                "present_in_served_inventory": present,
                "served_inventory_total": total,
                "retirement_action_retry_count": action_retry_count,
                "retirement_action_transient_errors": action_transient_errors,
                "served_inventory_retry_count": inventory_retry_count,
                "served_inventory_transient_errors": inventory_transient_errors,
            }
        )
        receipt["status"] = "pass" if receipt["hidden"] is True and present is False else "fail"
    except Exception as exc:  # noqa: BLE001 - cleanup evidence must remain available
        receipt["retirement_action_retry_count"] = action_retry_count
        receipt["retirement_action_transient_errors"] = action_transient_errors
        receipt["error"] = f"{type(exc).__name__}: {exc}"
    return receipt


class TranscriptShipper:
    """Own the disposable Machine Agent used by a live provider qualification.

    A managed provider bridge can create live control state without creating a
    transcript/archive projection.  The real machine path has a second local
    process—the engine connect daemon—that watches provider files and ships
    them.  Qualification must run that process too or hosted readiness checks
    are testing an artificial half-stack.
    """

    def __init__(
        self,
        process: subprocess.Popen[Any],
        log_stream: Any,
        receipt: dict[str, Any],
        *,
        engine: Path,
        repo_root: Path,
        api_url: str,
        machine_name: str,
        db_path: Path,
        engine_environment: dict[str, str],
        evidence_root: Path,
        redaction_secrets: tuple[str, ...],
        connect_command: list[str],
    ) -> None:
        self.process = process
        self.log_stream = log_stream
        self.receipt = receipt
        self.engine = engine
        self.repo_root = repo_root
        self.api_url = api_url
        self.machine_name = machine_name
        self.db_path = db_path
        self.engine_environment = engine_environment
        self.evidence_root = evidence_root
        self.redaction_secrets = tuple(secret for secret in redaction_secrets if secret)
        self.connect_command = tuple(connect_command)
        self._stopped = False

    def _redact(self, value: str) -> str:
        for secret in self.redaction_secrets:
            value = value.replace(secret, "<redacted>")
        return value

    def _database_diagnostics(self) -> dict[str, Any]:
        """Retain enough metadata to locate a SQLite ownership failure.

        The qualification sandbox is destroyed after every attempt. A bad DB
        header used to leave only SQLite error 26, making it impossible to tell
        whether the daemon created invalid state or the one-shot flush changed
        a valid database. This records no rows or transcript content.
        """

        diagnostic: dict[str, Any] = {
            "path_name": self.db_path.name,
            "exists": self.db_path.is_file(),
        }
        try:
            with self.db_path.open("rb") as stream:
                header = stream.read(16)
            diagnostic.update(
                {
                    "size_bytes": self.db_path.stat().st_size,
                    "header_hex": header.hex(),
                    "header_sha256": hashlib.sha256(header).hexdigest(),
                    "sqlite_header": header == b"SQLite format 3\x00",
                    "wal_size_bytes": self.db_path.with_name(f"{self.db_path.name}-wal").stat().st_size
                    if self.db_path.with_name(f"{self.db_path.name}-wal").is_file()
                    else 0,
                    "shm_size_bytes": self.db_path.with_name(f"{self.db_path.name}-shm").stat().st_size
                    if self.db_path.with_name(f"{self.db_path.name}-shm").is_file()
                    else 0,
                }
            )
            connection = sqlite3.connect(f"file:{self.db_path}?mode=ro", uri=True)
            try:
                row = connection.execute("PRAGMA quick_check").fetchone()
                diagnostic["quick_check"] = row[0] if row else None
            finally:
                connection.close()
        except (OSError, sqlite3.Error) as exc:
            diagnostic["error"] = f"{type(exc).__name__}: {exc}"
        return diagnostic

    def flush(self, label: str) -> dict[str, Any]:
        """Force a bounded scan before a hosted projection assertion."""

        # A fresh engine DB creates a fresh storage-v2 source epoch. The
        # Runtime Host only accepts epochs registered by the long-lived
        # daemon, so pause that daemon and reuse its enrolled DB for the
        # one-shot scan. Restart it before returning to the provider probe.
        command = [
            str(self.engine),
            "ship",
            "--url",
            self.api_url,
            "--db",
            str(self.db_path),
            "--machine-name",
            self.machine_name,
            "--json",
        ]
        daemon_was_live = self.process.poll() is None
        daemon_restart_error: str | None = None
        if daemon_was_live:
            self._terminate_daemon()
        database_before_ship = self._database_diagnostics()
        attempts: list[dict[str, Any]] = []
        log_sections: list[str] = []
        retry_reasons_seen: set[str] = set()
        # A failed admission quarantines the envelope and the next ship
        # invocation can reconcile a missing Cursor predecessor. A typed
        # storage-lane backpressure response is also safe to retry because the
        # same durable request body remains authoritative. Retry only those
        # explicit transient states, never arbitrary engine failures.
        for attempt in range(1, _TRANSCRIPT_SHIP_MAX_ATTEMPTS + 1):
            try:
                completed = subprocess.run(
                    command,
                    cwd=self.repo_root,
                    env=self.engine_environment,
                    capture_output=True,
                    text=True,
                    timeout=90,
                    check=False,
                )
            except subprocess.TimeoutExpired as exc:
                result = {
                    "status": "fail",
                    "label": label,
                    "exit_code": None,
                    "timed_out": True,
                    "stdout_sha256": hashlib.sha256(str(exc.stdout or "").encode()).hexdigest(),
                    "stderr_sha256": hashlib.sha256(str(exc.stderr or "").encode()).hexdigest(),
                }
                attempts.append(result)
                break
            except OSError as exc:
                result = {
                    "status": "fail",
                    "label": label,
                    "exit_code": None,
                    "error": f"{type(exc).__name__}: {exc}",
                }
                attempts.append(result)
                break
            stdout = self._redact(completed.stdout or "")
            stderr = self._redact(completed.stderr or "")
            try:
                summary = json.loads(completed.stdout)
            except (TypeError, json.JSONDecodeError):
                summary = {}
            if not isinstance(summary, dict):
                summary = {}
            result = {
                "status": "pass" if completed.returncode == 0 else "fail",
                "label": label,
                "exit_code": completed.returncode,
                "protocol": summary.get("protocol"),
                "files_scanned": summary.get("files_scanned"),
                "files_shipped": summary.get("files_shipped"),
                "events_shipped": summary.get("events_shipped"),
                "spool_replayed": summary.get("spool_replayed"),
                "stdout_sha256": hashlib.sha256(stdout.encode()).hexdigest(),
                "stderr_sha256": hashlib.sha256(stderr.encode()).hexdigest(),
            }
            attempt_retry_reason: str | None = None
            retry_delay_secs: float | None = None
            if completed.returncode != 0:
                busy_match = _STORAGE_LANE_BUSY_RE.search(stderr)
                if busy_match is not None:
                    advertised_delay_ms = int(busy_match.group("milliseconds"))
                    attempt_retry_reason = "storage_lane_busy"
                    retry_delay_secs = min(advertised_delay_ms / 1000, _STORAGE_LANE_BUSY_MAX_SLEEP_SECS)
                    result["retry_after_ms"] = advertised_delay_ms
                    result["retry_sleep_secs"] = retry_delay_secs
                elif "source_epoch_conflict_unresolved" in stderr:
                    attempt_retry_reason = "source_epoch_conflict_unresolved"
                elif all(
                    marker in stderr
                    for marker in (
                        "storage-v2 envelope POST returned 503",
                        '"code":"resource_exhausted"',
                        "catalog read lane is full",
                    )
                ):
                    result["failure_code"] = "storage_v2_catalog_read_lane_full"
                    result["http_status"] = 503
                    result["http_status_phrase"] = http.HTTPStatus.SERVICE_UNAVAILABLE.phrase
                    attempt_retry_reason = "storage_v2_catalog_read_lane_full"
                    retry_delay_secs = _TRANSCRIPT_CAPABILITY_RETRY_SLEEP_SECS
                    result["retry_sleep_secs"] = retry_delay_secs
                elif "storage-v2 capability request returned non-2xx" in stderr:
                    result["failure_code"] = "storage_v2_capability_request_failed"
                    status_match = _HTTP_STATUS_ERROR_RE.search(stderr)
                    status = int(status_match.group("status")) if status_match is not None else None
                    if status is not None:
                        result["http_status"] = status
                        try:
                            result["http_status_phrase"] = http.HTTPStatus(status).phrase
                        except ValueError:
                            pass
                    if status in {429, 502, 503, 504}:
                        attempt_retry_reason = "storage_v2_capability_unavailable"
                        retry_delay_secs = _TRANSCRIPT_CAPABILITY_RETRY_SLEEP_SECS
                        result["retry_sleep_secs"] = retry_delay_secs
                elif "storage-v2 capability request failed" in stderr and "operation timed out" in stderr:
                    result["failure_code"] = "storage_v2_capability_request_failed"
                    result["transport_error"] = "operation_timed_out"
                    attempt_retry_reason = "storage_v2_capability_unavailable"
                    retry_delay_secs = _TRANSCRIPT_CAPABILITY_RETRY_SLEEP_SECS
                    result["retry_sleep_secs"] = retry_delay_secs
            if attempt_retry_reason is not None:
                result["retry_reason"] = attempt_retry_reason
            attempts.append(result)
            log_sections.append(f"attempt {attempt}\nstdout:\n{stdout}\nstderr:\n{stderr}\n")
            if completed.returncode == 0:
                break
            if attempt_retry_reason is None or attempt_retry_reason in retry_reasons_seen or attempt >= _TRANSCRIPT_SHIP_MAX_ATTEMPTS:
                break
            retry_reasons_seen.add(attempt_retry_reason)
            if retry_delay_secs is None:
                continue
            time.sleep(retry_delay_secs)
        result = dict(attempts[-1])
        result["database_before_ship"] = database_before_ship
        result["database_after_ship"] = self._database_diagnostics()
        result["attempts"] = len(attempts)
        retry_reasons = [attempt["retry_reason"] for attempt in attempts if "retry_reason" in attempt]
        if retry_reasons:
            result["retry_reasons"] = retry_reasons
            result["retry_reason"] = retry_reasons[0] if len(set(retry_reasons)) == 1 else "mixed"
        retry_after_values = [attempt["retry_after_ms"] for attempt in attempts if "retry_after_ms" in attempt]
        if retry_after_values:
            result["retry_after_ms"] = retry_after_values[0]
            result["retry_after_ms_by_attempt"] = retry_after_values
        retry_sleep_values = [attempt["retry_sleep_secs"] for attempt in attempts if "retry_sleep_secs" in attempt]
        if retry_sleep_values:
            result["retry_sleep_secs"] = retry_sleep_values[0]
            result["retry_sleep_secs_by_attempt"] = retry_sleep_values
        log_path = self.evidence_root / f"transcript-flush-{label}.log"
        log_path.write_text("\n".join(log_sections), encoding="utf-8")
        result["log_path"] = str(log_path)
        if daemon_was_live:
            try:
                self._restart_daemon()
            except Exception as exc:  # noqa: BLE001 - retain restart evidence in the receipt
                daemon_restart_error = f"{type(exc).__name__}: {exc}"
                result["status"] = "fail"
        result["daemon_paused"] = daemon_was_live
        result["daemon_restarted"] = daemon_was_live and daemon_restart_error is None
        if daemon_restart_error:
            result["daemon_restart_error"] = daemon_restart_error
            result["database_after_restart_failure"] = self._database_diagnostics()
        return result

    def capture_cursor_projection_diagnostics(
        self,
        state: dict[str, Any],
        *,
        marker: str,
        label: str,
    ) -> str:
        """Retain source and engine state at the strict projection boundary.

        Cursor exposes provider activity through hooks before its transcript
        projections are necessarily visible to the engine.  This snapshot is
        diagnostic only: it never participates in acceptance.  It is kept
        deliberately metadata-only so a failed canary can distinguish provider
        persistence, source discovery, and engine capture without copying raw
        transcript content into the proof bundle.
        """

        return self._cursor_projection_snapshot(state, marker=marker, label=label)[0]

    def cursor_turn_delivery(self, state: dict[str, Any], *, marker: str, label: str) -> dict[str, Any]:
        """Retain the same snapshot and say whether the engine delivered the turn that carries ``marker``.

        See `cursor_turn_delivery`. This is read after a hosted wait gave up,
        to tell a reply the engine never shipped from one it shipped and the
        hosted transcript never served. It never turns a failure into a pass.
        """

        return cursor_turn_delivery(self._cursor_projection_snapshot(state, marker=marker, label=label)[1])

    def _cursor_projection_snapshot(self, state: dict[str, Any], *, marker: str, label: str) -> tuple[str, dict[str, Any]]:
        path = self.evidence_root / f"cursor-projection-diagnostics-{label}.json"
        try:
            payload = _cursor_projection_diagnostics(
                environment=self.engine_environment,
                state=state,
                marker=marker,
                engine_db_path=self.db_path,
                phase=label,
            )
        except Exception as exc:  # noqa: BLE001 - diagnostics never own the verdict
            payload = {
                "schema": "cursor_projection_diagnostics_unavailable.v1",
                "phase": label,
                "captured_at": now(),
                "provider": "cursor",
                "session_id": state.get("session_id"),
                "provider_session_id": state.get("provider_session_id"),
                "marker": marker,
                "status": "unavailable",
                "error": f"{type(exc).__name__}: {exc}",
            }
        _write_best_effort_json(path, payload)
        return str(path), payload

    def _terminate_daemon(self) -> str | None:
        signal_sent: str | None = None
        if self.process.poll() is None:
            try:
                os.killpg(self.process.pid, signal.SIGTERM)
                signal_sent = "SIGTERM"
            except ProcessLookupError:
                pass
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(self.process.pid, signal.SIGKILL)
                    signal_sent = "SIGKILL"
                except ProcessLookupError:
                    pass
                self.process.wait(timeout=5)
        self.log_stream.flush()
        return signal_sent

    def _restart_daemon(self) -> None:
        socket_path = Path(str(self.receipt["socket_path"]))
        try:
            socket_path.unlink()
        except FileNotFoundError:
            pass
        self.process = subprocess.Popen(
            list(self.connect_command),
            cwd=self.repo_root,
            env=self.engine_environment,
            stdin=subprocess.DEVNULL,
            stdout=self.log_stream,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            close_fds=True,
        )
        deadline = time.monotonic() + _SHIPPER_READY_SECONDS
        while time.monotonic() < deadline:
            if socket_path.exists():
                return
            if self.process.poll() is not None:
                raise RuntimeError(f"Longhouse transcript shipper exited during restart (exit_code={self.process.returncode})")
            time.sleep(0.1)
        raise RuntimeError("Longhouse transcript shipper did not become ready after flush")

    def stop(self) -> dict[str, Any]:
        if self._stopped:
            return self.receipt
        self._stopped = True
        signal_sent = self._terminate_daemon()
        self.receipt.update(
            {
                "stopped": True,
                "signal": signal_sent,
                "exit_code": self.process.returncode,
                "process_dead": self.process.poll() is not None,
                "process_group_dead": wait_process_group_dead(self.process.pid),
            }
        )
        try:
            self.log_stream.close()
        except OSError:
            pass
        return self.receipt


class PtyProcess:
    def __init__(self, argv: list[str], *, cwd: Path, env: dict[str, str], recording: Path) -> None:
        master, slave = pty.openpty()
        self._master_lock = threading.Lock()
        self.master = master
        self.master_close_timed_out = False
        self.recording = recording
        self.claude_permission_acceptance_sent = False
        self.claude_development_channel_acceptance_sent = False
        self.claude_development_channel_prompt_seen_at: float | None = None
        self.cursor_workspace_trust_sent = False
        self._closed = False
        self._recording_incomplete = False
        self._reader: OwnedPtyReader | None = None
        process: subprocess.Popen[bytes] | None = None
        slave_fd = slave
        try:
            termios.tcsetwinsize(slave, (40, 140))
            self.recording.parent.mkdir(parents=True, exist_ok=True)
            process = subprocess.Popen(
                argv,
                cwd=cwd,
                env=env,
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                start_new_session=True,
                close_fds=True,
            )
            self.process = process
            os.close(slave_fd)
            slave_fd = -1
            os.set_blocking(master, False)
            self._reader = OwnedPtyReader.start(
                master,
                recording,
                mode="ab",
                max_tail_bytes=_MAX_PENDING_PTY_BUFFER_BYTES,
                thread_name=f"pty-reader-{process.pid}",
            )
        except BaseException:
            if process is not None:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except (PermissionError, ProcessLookupError):
                    pass
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
            if slave_fd >= 0:
                try:
                    os.close(slave_fd)
                except OSError:
                    pass
            if self._reader is not None:
                try:
                    self._reader.close()
                except Exception:
                    pass
            self._close_master()
            try:
                recording.unlink(missing_ok=True)
            except OSError:
                pass
            self._closed = True
            raise

    @property
    def pid(self) -> int:
        return self.process.pid

    def _close_master(self) -> bool:
        if not self._master_lock.acquire(timeout=_PTY_TEARDOWN_LOCK_TIMEOUT_SECONDS):
            self.master_close_timed_out = True
            self._mark_recording_incomplete()
            return False
        try:
            master = self.master
            if master < 0:
                return True
            self.master = -1
        finally:
            self._master_lock.release()
        try:
            os.close(master)
        except OSError:
            pass
        return True

    def _mark_recording_incomplete(self) -> None:
        self._recording_incomplete = True
        if self._reader is not None:
            self._reader.mark_incomplete()

    @property
    def recording_incomplete(self) -> bool:
        return self._recording_incomplete or (self._reader is not None and self._reader.recording_incomplete)

    def _reader_or_raise(self) -> OwnedPtyReader:
        if self._reader is None:
            raise RuntimeError("PTY recording reader did not start")
        return self._reader

    def drain(self, *, reader_join_timeout: float = 2.0) -> bytes:
        reader = self._reader_or_raise()
        if self.process.poll() is not None:
            reader.join(reader_join_timeout)
        return reader.drain()

    @property
    def dropped_output_bytes(self) -> int:
        return self._reader_or_raise().dropped_output_bytes

    @property
    def reader_eof_reached(self) -> bool:
        return self._reader_or_raise().reader_eof_reached

    @property
    def reader_eof_join_timed_out(self) -> bool:
        return self._reader_or_raise().reader_eof_join_timed_out

    @property
    def reader_join_timed_out(self) -> bool:
        return self._reader_or_raise().reader_join_timed_out

    @property
    def reader_wake_timed_out(self) -> bool:
        return self._reader_or_raise().wake_timed_out

    @property
    def recording_lock_timed_out(self) -> bool:
        return self._reader_or_raise().recording_lock_timed_out

    @property
    def reader_state_lock_timed_out(self) -> bool:
        return self._reader_or_raise().reader_state_lock_timed_out

    @property
    def reader_error(self) -> str | None:
        return self._reader_or_raise().reader_error

    def send(self, text: str) -> None:
        with self._master_lock:
            if self.master < 0:
                raise OSError(errno.EBADF, os.strerror(errno.EBADF))
            os.write(self.master, text.encode())

    def wait(self, timeout: float, *, reader_join_timeout: float | None = None) -> int | None:
        deadline = time.monotonic() + timeout
        while self.process.poll() is None and time.monotonic() < deadline:
            remaining = max(0.0, deadline - time.monotonic())
            try:
                self.drain(reader_join_timeout=remaining)
            except OSError:
                pass
            if self.process.poll() is None:
                time.sleep(min(0.1, max(0.0, deadline - time.monotonic())))
        exit_code = self.process.poll()
        if exit_code is None:
            try:
                self.drain(reader_join_timeout=0.0)
            except OSError:
                pass
            exit_code = self.process.poll()
        if exit_code is not None:
            if reader_join_timeout is None:
                join_timeout = max(0.0, deadline - time.monotonic()) if timeout > 0 else 2.0
            else:
                join_timeout = max(0.0, reader_join_timeout)
                if timeout > 0:
                    join_timeout = min(join_timeout, max(0.0, deadline - time.monotonic()))
            reader = self._reader_or_raise()
            if not reader.join(join_timeout):
                reader.reader_eof_join_timed_out = True
            try:
                reader.drain()
            except OSError:
                pass
        return exit_code

    def settle(self, *, minimum: float = 0.75, quiet: float = 0.35, timeout: float = 5.0) -> bytes:
        """Drain the PTY until the upstream TUI has had time to attach."""

        deadline = time.monotonic() + timeout
        minimum_deadline = time.monotonic() + minimum
        quiet_deadline: float | None = None
        captured = bytearray()
        while time.monotonic() < deadline:
            remaining = max(0.0, deadline - time.monotonic())
            if self.process.poll() is not None:
                self._reader_or_raise().join(remaining)
                captured.extend(self._reader_or_raise().drain())
                return bytes(captured)
            chunk = self.drain(reader_join_timeout=remaining)
            if chunk:
                captured.extend(chunk)
                quiet_deadline = time.monotonic() + quiet
            now = time.monotonic()
            if now >= minimum_deadline and (quiet_deadline is None or now >= quiet_deadline):
                return bytes(captured)
            time.sleep(0.05)
        captured.extend(self.drain(reader_join_timeout=0.0))
        return bytes(captured)

    def kill_group(self, sig: int) -> None:
        if self.process.poll() is None:
            os.killpg(self.process.pid, sig)

    def finalize_recording(self, timeout: float = 2.0) -> bool:
        reader = self._reader_or_raise()
        finalized = reader.finalize_recording(timeout)
        if not finalized:
            self._mark_recording_incomplete()
        return finalized

    def close(self) -> None:
        if self._closed:
            return
        reader = self._reader_or_raise()
        try:
            if not reader.close():
                self._mark_recording_incomplete()
        finally:
            self._closed = self._close_master() or self.master < 0


def _write_best_effort_json(path: Path, payload: object) -> bool:
    """Write diagnostic evidence without taking ownership of the verdict."""

    try:
        write_json(path, payload)
    except Exception:  # noqa: BLE001 - diagnostic persistence is non-authoritative
        return False
    return True


def wait_process_group_dead(pid: int, timeout: float = 5) -> bool:
    return poll(lambda: _process_group_dead(pid), timeout=timeout, interval=0.1)


def wait_pid_dead(pid: int, timeout: float = 5) -> bool:
    return poll(lambda: _pid_dead(pid), timeout=timeout, interval=0.1)


def _provision_transcript_roots(home: Path, environment: dict[str, str]) -> None:
    """Create the provider roots the real engine discovers at startup."""

    xdg_config_home = Path(str(environment.get("XDG_CONFIG_HOME") or home / ".config"))
    roots = [
        home / ".codex" / "sessions",
        # Pi's default session root is derived from HOME when the Console
        # payload does not supply PI_CODING_AGENT_SESSION_DIR. Discovery
        # canonicalizes only roots that exist before engine startup, so this
        # must be provisioned alongside the other native stores.
        home / ".pi" / "agent" / "sessions",
        # The legacy Longhouse Pi source remains a discovery candidate for
        # imported sessions, so keep it present in the same startup snapshot.
        home / ".longhouse" / "agent" / "pi-console",
        home / ".gemini" / "antigravity-cli" / "brain",
        home / ".gemini" / "antigravity" / "brain",
        home / ".gemini" / "tmp",
        home / ".local" / "share" / "opencode",
        xdg_config_home / "cursor" / "chats",
        # Cursor's durable project store is the authoritative source for
        # resumed conversations.  Create the discovery root before the
        # Machine Agent starts so the initial launch and the resumed launch
        # use one enrolled storage-v2 source instead of switching from the
        # JSONL mirror to a newly discovered store on restart.
        home / ".cursor" / "projects",
        home / ".longhouse" / "agent" / "cursor-acp-source",
        home / ".local" / "share" / "omp",
        home / ".local" / "share" / "omp" / "sessions",
    ]
    configured_claude_dir = str(environment.get("CLAUDE_CONFIG_DIR") or "").strip()
    roots.append(Path(configured_claude_dir) / "projects" if configured_claude_dir else home / ".claude" / "projects")
    for path in roots:
        path.mkdir(mode=0o700, parents=True, exist_ok=True)


# The readiness socket appears only after every provider watcher is armed. On a
# loaded macOS host FSEvents registration alone took ~20s per run, so 30s turned
# a slow start into a false harness failure. Still bounded.
_SHIPPER_READY_SECONDS = 90


def start_transcript_shipper(
    provider: str,
    args: argparse.Namespace,
    *,
    home: Path,
    environment: dict[str, str],
    evidence_root: Path,
    longhouse_home: Path | None = None,
) -> TranscriptShipper:
    """Start the same file-watching Machine Agent used outside the factory."""

    # This helper owns its nested evidence tree. Callers should not need to
    # duplicate its internal log layout merely to make the first open succeed.
    evidence_root.mkdir(mode=0o700, parents=True, exist_ok=True)
    _provision_transcript_roots(home, environment)
    engine_longhouse_home = longhouse_home or (home / ".longhouse")
    machine_dir = engine_longhouse_home / "machine"
    agent_dir = engine_longhouse_home / "agent"
    machine_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    agent_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    capabilities = _api_json(args.api_url, args.agents_token, "storage/v2/capabilities")
    machine_id = str(capabilities.get("machine_id") or "").strip()
    if not machine_id:
        raise RuntimeError("Runtime Host storage capabilities did not return the authenticated machine identity")
    write_json(
        machine_dir / "state.json",
        {"runtime_url": args.api_url, "machine_name": machine_id},
    )
    token_path = machine_dir / "device-token"
    token_path.write_text(args.agents_token.strip() + "\n", encoding="utf-8")
    os.chmod(token_path, 0o600)
    db_path = agent_dir / "longhouse-shipper.db"
    socket_path = agent_dir / "transcript-wake.sock"
    log_path = evidence_root / "transcript-shipper.log"
    log_stream = log_path.open("w", encoding="utf-8")
    engine_environment = dict(environment)
    engine_environment["HOME"] = str(home)
    engine_environment["LONGHOUSE_HOME"] = str(engine_longhouse_home)
    engine_environment.setdefault("RUST_LOG", "longhouse_engine=info")
    longhouse_cli = getattr(args, "longhouse_cli", None)
    if longhouse_cli:
        # As on an installed machine, the Machine Agent finds `longhouse` on its PATH. Pi's contract requires it
        # (requires_longhouse_cli): without it the engine advertises no pi.* control, and every input the app sends to a
        # Pi session stays queued with "does not advertise this capability".
        engine_environment["PATH"] = os.pathsep.join(
            [str(Path(longhouse_cli).absolute().parent), engine_environment.get("PATH") or os.environ.get("PATH", "")]
        )
    environment["LONGHOUSE_HOME"] = str(engine_longhouse_home)
    if provider != "claude":
        # A Codex/OpenCode/Cursor qualification may inherit the factory's
        # staged Claude profile. Do not let the shipper use that profile as a
        # second machine source.
        engine_environment.pop("CLAUDE_CONFIG_DIR", None)
    command = [
        str(args.engine),
        "connect",
        "--url",
        args.api_url,
        "--db",
        str(db_path),
        "--machine-name",
        machine_id,
        "--fallback-scan-secs",
        "1",
        "--spool-replay-secs",
        "1",
        "--archive-repair-mode",
        "drain",
        "--log-dir",
        str(evidence_root / "engine-logs"),
    ]
    process = subprocess.Popen(
        command,
        cwd=args.repo_root,
        env=engine_environment,
        stdin=subprocess.DEVNULL,
        stdout=log_stream,
        stderr=subprocess.STDOUT,
        start_new_session=True,
        close_fds=True,
    )
    deadline = time.monotonic() + _SHIPPER_READY_SECONDS
    while time.monotonic() < deadline:
        if socket_path.exists():
            receipt = {
                "status": "started",
                "provider": provider,
                "engine_path": str(args.engine),
                "pid": process.pid,
                "machine_name": machine_id,
                "socket_path": str(socket_path),
                "db_path": str(db_path),
                "log_dir": str(evidence_root / "engine-logs"),
                "ready": True,
            }
            return TranscriptShipper(
                process,
                log_stream,
                receipt,
                engine=args.engine,
                repo_root=args.repo_root,
                api_url=args.api_url,
                machine_name=machine_id,
                db_path=db_path,
                engine_environment=engine_environment,
                evidence_root=evidence_root,
                redaction_secrets=(*qualification_secrets(environment, args.agents_token),),
                connect_command=command,
            )
        if process.poll() is not None:
            log_stream.flush()
            try:
                detail = log_path.read_text(encoding="utf-8", errors="replace")[-2000:]
            except OSError:
                detail = ""
            log_stream.close()
            raise RuntimeError(
                "Longhouse transcript shipper exited before readiness "
                f"(provider={provider}, exit_code={process.returncode}, log={detail!r})"
            )
        time.sleep(0.1)
    process.kill()
    process.wait(timeout=5)
    log_stream.close()
    raise RuntimeError(f"Longhouse transcript shipper did not become ready for {provider}")


def _read_json(path: Path) -> dict[str, Any]:
    payload = json.loads(path.read_text(encoding="utf-8"))
    return payload if isinstance(payload, dict) else {}


def _terminal_text(path: Path) -> str:
    try:
        raw = path.read_bytes()
    except OSError:
        return ""
    return _ANSI_CONTROL_RE.sub("", raw.decode("utf-8", "replace"))


def latest_claude_startup_prompt(compact_terminal: str) -> str | None:
    """Return the newest Claude choice prompt in an append-only recording."""

    positions = {
        "permission": compact_terminal.rfind("Yes,Iaccept"),
        "trust": compact_terminal.rfind("Yes,Itrustthisfolder"),
        "channel": compact_terminal.rfind("Iamusingthisforlocaldevelopment"),
        "theme": compact_terminal.rfind("Choosethetextstyle"),
        "api_key": compact_terminal.rfind("DetectedacustomAPIkey"),
        "security_notes": max(compact_terminal.rfind("Securitynotes"), compact_terminal.rfind("PressEnte")),
    }
    prompt, position = max(positions.items(), key=lambda item: item[1])
    return prompt if position >= 0 else None


def _accept_claude_permission_prompt(process: PtyProcess) -> None:
    """Accept Claude's first-run bypass-permissions acknowledgement.

    The managed facade deliberately launches Claude in the sandboxed bypass
    mode used by the qualification.  Recent Claude builds add a native TUI
    acknowledgement for that mode before they publish the channel state.  It
    is a provider startup control record, not a user turn, so the live probe
    must acknowledge it before looking for the registered session.
    """

    if getattr(process, "claude_permission_acceptance_sent", False):
        return
    compact = re.sub(r"\s+", "", _terminal_text(process.recording))
    if "1.No,exit" in compact and "2.Yes,Iaccept" in compact:
        # The provider renders numbered choices and accepts the visible
        # choice key directly. This avoids depending on whether its selector
        # currently installed normal- or application-cursor mode.
        process.send("2\r")
        process.claude_permission_acceptance_sent = True
        return
    if "No,exit" not in compact or "Yes,Iaccept" not in compact:
        return

    # Claude 2.1.252 also renders this as an unnumbered, safety-first
    # selector. Give the initial screen and the selection repaint their own
    # boundaries; either key can be lost when it shares a render boundary.
    now = time.monotonic()
    seen_at = getattr(process, "claude_permission_prompt_seen_at", None)
    if seen_at is None:
        process.claude_permission_prompt_seen_at = now
        return
    selected_at = getattr(process, "claude_permission_selection_sent_at", None)
    if selected_at is None:
        if now - seen_at < 1.0:
            return
        process.send("\x1b[B")
        process.claude_permission_selection_sent_at = now
        return
    if now - selected_at < 1.0:
        return
    process.send("\r")
    process.claude_permission_acceptance_sent = True


# --- OpenCode's own server: the authority on whether a session is busy ---------


def prepare_claude_profile(
    *,
    binary: Path,
    home: Path,
    workspace: Path,
    environment: dict[str, str],
    recording: Path,
    timeout: float = 90.0,
) -> dict[str, Any]:
    """Onboard the disposable Claude profile, then give it the user's skip-permissions default.

    Helm adds no permission flag of its own, so every harness that launches Claude Helm stands in for a user who chose
    to skip permission prompts, through the user's own settings: Claude 2.1.x otherwise defaults to Auto mode and parks
    a scripted tool call at a prompt nobody answers.
    """

    result = _onboard_claude_profile(
        binary=binary, home=home, workspace=workspace, environment=environment, recording=recording, timeout=timeout
    )
    config_dir = Path(str(environment.get("CLAUDE_CONFIG_DIR") or home / ".claude"))
    settings = config_dir / "settings.json"
    try:
        current = json.loads(settings.read_text(encoding="utf-8")) if settings.exists() else {}
    except (OSError, json.JSONDecodeError):
        current = {}
    current["skipDangerousModePermissionPrompt"] = True
    current.setdefault("permissions", {})["defaultMode"] = "bypassPermissions"
    settings.write_text(json.dumps(current), encoding="utf-8")
    return result


def _onboard_claude_profile(
    *,
    binary: Path,
    home: Path,
    workspace: Path,
    environment: dict[str, str],
    recording: Path,
    timeout: float = 90.0,
) -> dict[str, Any]:
    """Complete Claude's real first-run onboarding in the disposable profile.

    Claude persists this setup outside the Longhouse channel state. Launching
    the managed facade against a fresh profile otherwise leaves it at the
    theme/API-key/trust screens and no native channel state can be observed.
    """

    configured = str(environment.get("CLAUDE_CONFIG_DIR") or "").strip()
    config_dir = Path(configured) if configured else home / ".claude"
    config_dir.mkdir(parents=True, exist_ok=True)
    environment["CLAUDE_CONFIG_DIR"] = str(config_dir)
    bootstrap_environment = dict(environment)
    bootstrap_environment["HOME"] = str(home)
    process = PtyProcess(
        [str(binary), "--name", "Longhouse qualification bootstrap", "--permission-mode", "dontAsk"],
        cwd=workspace,
        env=bootstrap_environment,
        recording=recording,
    )
    theme_attempts = 0
    api_key_attempts = 0
    security_notes_attempts = 0
    confirmed_trust = False
    trust_prompt_seen_at: float | None = None
    trust_selection_sent_at: float | None = None
    started = time.monotonic()
    try:
        deadline = started + timeout
        while time.monotonic() < deadline:
            process.drain()
            if process.process.poll() is not None:
                raise RuntimeError("Claude onboarding process exited before profile completion")
            compact = re.sub(r"\s+", "", _terminal_text(recording))
            if "ClaudeCode" in compact and "Welcomeback!" in compact:
                process.send("\x04")
                process.wait(10)
                return {
                    "status": "pass",
                    "profile": "isolated_disposable",
                    "config_dir": str(config_dir),
                    "completion_signal": "main_tui",
                    "has_completed_onboarding": False,
                    "theme_attempts": theme_attempts,
                    "api_key_attempts": api_key_attempts,
                    "security_notes_attempts": security_notes_attempts,
                    "trust_confirmed": confirmed_trust,
                    "duration_seconds": round(time.monotonic() - started, 3),
                }
            startup_prompt = latest_claude_startup_prompt(compact)
            if startup_prompt == "permission":
                _accept_claude_permission_prompt(process)
            elif startup_prompt == "theme" and theme_attempts == 0:
                process.send("\r")
                theme_attempts += 1
            elif startup_prompt == "api_key" and api_key_attempts == 0:
                process.send("\x1b[A")
                api_key_attempts = 1
            elif startup_prompt == "api_key" and api_key_attempts == 1:
                process.send("\r")
                api_key_attempts = 2
            elif startup_prompt == "security_notes" and security_notes_attempts == 0:
                process.send("\r")
                security_notes_attempts += 1
            elif not confirmed_trust and startup_prompt == "trust":
                # Claude's safety-first selector defaults to ``No, exit``.
                # Give both the initial selector and its changed selection a
                # full repaint boundary before sending the next key.
                now = time.monotonic()
                if trust_prompt_seen_at is None:
                    trust_prompt_seen_at = now
                elif trust_selection_sent_at is None and now - trust_prompt_seen_at >= 1.0:
                    process.send("\x1b[B")
                    trust_selection_sent_at = now
                elif trust_selection_sent_at is not None and now - trust_selection_sent_at >= 1.0:
                    process.send("\r")
                    confirmed_trust = True
            else:
                try:
                    profile = json.loads((config_dir / ".claude.json").read_text(encoding="utf-8"))
                except (OSError, json.JSONDecodeError):
                    profile = {}
                approved = profile.get("customApiKeyResponses") if isinstance(profile, dict) else None
                if (
                    isinstance(profile, dict)
                    and profile.get("hasCompletedOnboarding") is True
                    and isinstance(approved, dict)
                    and bool(approved.get("approved"))
                ):
                    process.send("\x04")
                    process.wait(10)
                    return {
                        "status": "pass",
                        "profile": "isolated_disposable",
                        "config_dir": str(config_dir),
                        "has_completed_onboarding": True,
                        "theme_attempts": theme_attempts,
                        "api_key_attempts": api_key_attempts,
                        "security_notes_attempts": security_notes_attempts,
                        "trust_confirmed": confirmed_trust,
                        "duration_seconds": round(time.monotonic() - started, 3),
                    }
            time.sleep(0.1)
        raise RuntimeError(
            "Claude onboarding did not complete "
            f"(theme={theme_attempts}, api_key={api_key_attempts}, security={security_notes_attempts}, trust={confirmed_trust})"
        )
    finally:
        if process.process.poll() is None:
            process.kill_group(signal.SIGKILL)
            process.wait(5)
        process.close()


def redact_state_for_evidence(value: Any) -> Any:
    """Keep provider identity state useful without retaining bridge secrets."""

    if isinstance(value, dict):
        redacted: dict[str, Any] = {}
        for key, item in value.items():
            normalized = str(key).strip().lower().replace("-", "_")
            if _EVIDENCE_SECRET_KEY_RE.search(normalized) or normalized.endswith(("_token", "_secret", "_password", "_api_key")):
                redacted[str(key)] = "<redacted>"
            else:
                redacted[str(key)] = redact_state_for_evidence(item)
        return redacted
    if isinstance(value, list):
        return [redact_state_for_evidence(item) for item in value]
    return value


_api_json = functools.partial(runtime_host_json, timeout=10)


def _cursor_file_observation(path: Path, *, marker: str) -> dict[str, Any]:
    """Hash a provider file and report marker presence without retaining text."""

    digest = hashlib.sha256()
    marker_bytes = marker.encode("utf-8")
    overlap = b""
    marker_count = 0
    total_bytes = 0
    try:
        with path.open("rb") as stream:
            while True:
                chunk = stream.read(1024 * 1024)
                if not chunk:
                    break
                digest.update(chunk)
                total_bytes += len(chunk)
                window = overlap + chunk
                marker_count += window.count(marker_bytes)
                overlap = window[-max(0, len(marker_bytes) - 1) :]
        stat = path.stat()
    except OSError as exc:
        return {
            "path": str(path),
            "read_error": f"{type(exc).__name__}: {exc}",
        }
    return {
        "path": str(path),
        "size": total_bytes,
        "mtime_ns": stat.st_mtime_ns,
        "sha256": f"sha256:{digest.hexdigest()}",
        "marker_observed": marker_count > 0,
        "marker_count": marker_count,
    }


def _cursor_sqlite_observation(path: Path, *, marker: str) -> dict[str, Any]:
    """Observe Cursor SQLite metadata in read-only mode, never checkpointing WAL."""

    observation = _cursor_file_observation(path, marker=marker)
    if "read_error" in observation:
        return {"kind": "store_db", **observation}
    try:
        connection = open_readonly(path, timeout=1.0)
        try:
            tables = {str(row[0]) for row in connection.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
            table_counts: dict[str, int] = {}
            for table in ("meta", "blobs"):
                if table in tables:
                    table_counts[table] = int(connection.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0])
            root_meta = connection.execute("SELECT value FROM meta WHERE key = '0'").fetchone() if "meta" in tables else None
        finally:
            connection.close()
    except sqlite3.Error as exc:
        return {"kind": "store_db", **observation, "sqlite_error": f"{type(exc).__name__}: {exc}"}
    return {
        "kind": "store_db",
        **observation,
        "sqlite_tables": sorted(tables),
        "sqlite_counts": table_counts,
        # Whose conversation this store is and the root it stands at: ids, never content.
        **_cursor_store_root(root_meta[0] if root_meta else None),
    }


def _cursor_store_root(meta_value: object) -> dict[str, str | None]:
    """A Cursor store's conversation and latest root, from its ``meta['0']`` as the engine reads it (hex-encoded JSON)."""

    try:
        text = meta_value.decode("utf-8") if isinstance(meta_value, bytes) else str(meta_value or "")
        try:
            metadata = json.loads(bytes.fromhex(text.strip()))
        except ValueError:
            metadata = json.loads(text)
    except (UnicodeDecodeError, ValueError):
        metadata = None

    def named(key: str) -> str | None:
        value = metadata.get(key) if isinstance(metadata, dict) else None
        return value if isinstance(value, str) and value else None

    return {"conversation_uuid": named("agentId"), "latest_root_blob_id": named("latestRootBlobId")}


def cursor_turn_delivery(snapshot: Mapping[str, Any]) -> dict[str, Any]:
    """Whether the engine captured and shipped one Cursor turn, from a projection snapshot.

    Delivery is counted over the turn, whoever shipped: the engine's daemon
    ships a record as soon as it sees it and a proof's one-shot flush ships
    whatever is left, so "this flush shipped events" says which of the two got
    there first and nothing about whether the turn was delivered.

    Cursor keeps a conversation in two places and the engine ships both, each
    as a source epoch with its own measure. Every comparison here is between
    two quantities of the same kind, as the engine itself sets them.

    The store (``store.db``) is what the transcript is rendered from
    (``engine/src/cursor_visibility.rs``: "store.db is the render authority").
    Its epoch is ``cursor-store-v1:<conversation>`` and its positions count
    records (``cursor_store_source.rs``: ``range_end`` is the last record's
    position plus one). The engine has what it needs to render the store as it
    stands when the root it has recorded is the store's latest root: it
    records a root "only after every reference needed to render this
    transition is durable". It has shipped that when the epoch's durable
    position has reached the number of records captured.

    The agent transcript (``agent-transcripts/<id>.jsonl``) is Cursor's lossy
    projection of the same conversation, shipped as a raw archive. Its epoch
    is ``path-sha256:<sha256 of the path>`` and its positions are bytes of
    the file (``storage_v2_shipper``: ``range_end`` is the byte length read;
    the engine's durability audit compares the lane cursor with the file's
    length). It is where this proof can see that Cursor wrote the reply: the
    file names the turn's marker at least twice, the prompt and the reply.

    The turn is delivered when all of that holds and no envelope of the
    session's epochs is waiting to be sent. ``known`` is False when the
    snapshot does not hold what the judgement needs (it could not be taken, or
    it predates the store's root being recorded); then nothing is said either
    way.
    """

    files = [item for item in snapshot.get("files") or [] if isinstance(item, Mapping)]
    engine = snapshot.get("engine_db") if isinstance(snapshot.get("engine_db"), Mapping) else {}
    tables = engine.get("table_rows") if isinstance(engine.get("table_rows"), Mapping) else {}

    def rows(table: str) -> list[Mapping[str, Any]]:
        value = tables.get(table)
        return [row for row in value if isinstance(row, Mapping)] if isinstance(value, list) else []

    session_id = snapshot.get("session_id")
    conversation = str(snapshot.get("provider_session_id") or "")
    bound = [row for row in rows("source_epoch_registry") if session_id and row.get("bound_session_id") == session_id]
    shipped = {
        row.get("source_epoch"): row["last_position"]
        for row in rows("source_epoch_lane_state")
        if row.get("lane") == "durable" and type(row.get("last_position")) is int
    }

    def open_epoch(source_id: str) -> Mapping[str, Any] | None:
        return next((row for row in bound if row.get("opaque_source_id") == source_id and not row.get("ended_at")), None)

    # The projection, in bytes.
    transcripts = [
        item
        for item in files
        if item.get("kind") == "agent_transcript"
        and isinstance(item.get("path"), str)
        and type(item.get("size")) is int
        and type(item.get("marker_count")) is int
    ]
    transcript = max(transcripts, key=lambda item: item["marker_count"], default=None)
    projection = open_epoch("path-sha256:" + hashlib.sha256(transcript["path"].encode("utf-8")).hexdigest()) if transcript else None
    projection_bytes = transcript["size"] if transcript else None
    projection_shipped_bytes = shipped.get(projection.get("source_epoch")) if projection else None

    # The store, in records, and the root it stands at.
    store = open_epoch(f"cursor-store-v1:{conversation}") if conversation else None
    captured_records = store.get("max_observed_len") if store and type(store.get("max_observed_len")) is int else None
    shipped_records = shipped.get(store.get("source_epoch")) if store else None
    # This conversation's store, by the conversation its own metadata names: a
    # snapshot can hold the stores of other conversations of the same home.
    store_roots = [
        item.get("latest_root_blob_id")
        for item in files
        if item.get("kind") == "store_db" and conversation and item.get("conversation_uuid") == conversation
    ]
    store_root = next((value for value in store_roots if isinstance(value, str) and value), None)
    engine_root = next(
        (row.get("root_blob_id") for row in rows("cursor_store_root_state") if row.get("conversation_uuid") == conversation),
        None,
    )

    pending = sum(1 for row in rows("pending_source_envelope") if row.get("source_epoch") in {row.get("source_epoch") for row in bound})
    known = (
        all(table in tables for table in ("source_epoch_registry", "source_epoch_lane_state", "cursor_store_root_state"))
        and store_root is not None
        and transcript is not None
    )
    reply_written = bool(transcript) and transcript["marker_count"] >= 2
    store_root_captured = store_root is not None and engine_root == store_root
    store_shipped = captured_records is not None and shipped_records is not None and shipped_records >= captured_records
    projection_shipped = (
        projection_bytes is not None and projection_shipped_bytes is not None and projection_shipped_bytes >= projection_bytes
    )
    return {
        "known": known,
        "source_holds_prompt_and_reply": reply_written,
        "store_root_captured": store_root_captured,
        "store_captured_records": captured_records,
        "store_shipped_records": shipped_records,
        "projection_bytes": projection_bytes,
        "projection_shipped_bytes": projection_shipped_bytes,
        "pending_envelopes": pending,
        "delivered": bool(known and reply_written and store_root_captured and store_shipped and projection_shipped and pending == 0),
    }


def _cursor_engine_db_observation(path: Path) -> dict[str, Any]:
    """Summarize engine state tables without copying transcript or credentials.

    Counts alone cannot distinguish a host-side source-epoch loss from a local
    lineage decision. Keep bounded identity and position rows as diagnostic
    evidence so a retained Cursor failure can be reconstructed without storing
    the compressed request body or transcript payload.
    """

    if not path.exists():
        return {"path": str(path), "present": False}
    try:
        connection = sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True, timeout=1.0)
        try:
            connection.execute("BEGIN DEFERRED")
            tables = {str(row[0]) for row in connection.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
            table_counts: dict[str, int] = {}
            table_counts_errors: dict[str, str] = {}
            table_rows: dict[str, list[dict[str, Any]]] = {}
            table_rows_errors: dict[str, str] = {}
            for table in (
                "source_epoch_registry",
                "source_epoch_lane_state",
                "pending_source_envelope",
                "cursor_store_raw_record",
                "cursor_store_capture_cursor",
                "cursor_store_root_state",
            ):
                if table in tables:
                    try:
                        table_counts[table] = int(connection.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0])
                    except sqlite3.Error as exc:
                        table_counts_errors[table] = f"{type(exc).__name__}: {exc}"
            row_specs = {
                "source_epoch_registry": (
                    "source_epoch",
                    "provider",
                    "opaque_source_id",
                    "predecessor_epoch",
                    "start_reason",
                    "max_observed_len",
                    "source_revision",
                    "bound_session_id",
                    "provider_session_id",
                    "file_incarnation",
                    "wake_at",
                    "created_at",
                    "updated_at",
                    "ended_at",
                    "end_reason",
                ),
                "source_epoch_lane_state": ("source_epoch", "lane", "last_position", "updated_at"),
                "pending_source_envelope": (
                    "source_epoch",
                    "source_path",
                    "range_start",
                    "range_end",
                    "envelope_id",
                    "raw_bytes",
                    "event_count",
                    "has_reply_evidence",
                    "has_more",
                    "created_at",
                    "attempt_count",
                    "last_attempt_at",
                    "blocked_at",
                    "block_kind",
                    "block_detail",
                ),
                "cursor_store_raw_record": ("source_epoch", "source_position", "record_hash"),
                "cursor_store_capture_cursor": ("source_epoch", "last_blob_id", "updated_at"),
                # Ids only: the ordered message ids the engine also keeps are not copied.
                "cursor_store_root_state": ("conversation_uuid", "root_blob_id", "updated_at"),
            }
            for table, requested_columns in row_specs.items():
                if table not in tables:
                    continue
                try:
                    available = {str(row[1]) for row in connection.execute(f"PRAGMA table_info({table})").fetchall()}
                    columns = [column for column in requested_columns if column in available]
                    if not columns:
                        continue
                    select_columns = ", ".join(columns)
                    try:
                        rows = connection.execute(f"SELECT {select_columns} FROM {table} ORDER BY rowid DESC LIMIT 128").fetchall()
                    except sqlite3.Error:
                        rows = connection.execute(f"SELECT {select_columns} FROM {table} LIMIT 128").fetchall()
                    serialized_rows: list[dict[str, Any]] = []
                    for row in rows:
                        serialized = dict(zip(columns, row, strict=True))
                        raw_detail = serialized.get("block_detail")
                        if isinstance(raw_detail, str) and not _SAFE_DIAGNOSTIC_DETAIL_RE.fullmatch(raw_detail):
                            serialized["block_detail_sha256"] = hashlib.sha256(raw_detail.encode()).hexdigest()
                            serialized["block_detail_length"] = len(raw_detail)
                            serialized["block_detail"] = "<omitted>"
                        serialized_rows.append(serialized)
                    table_rows[table] = serialized_rows
                except sqlite3.Error as exc:
                    table_rows_errors[table] = f"{type(exc).__name__}: {exc}"
        finally:
            connection.close()
    except sqlite3.Error as exc:
        return {"path": str(path), "present": True, "sqlite_error": f"{type(exc).__name__}: {exc}"}
    observation = {
        "path": str(path),
        "present": True,
        "sqlite_tables": sorted(tables),
        "sqlite_counts": table_counts,
        "table_rows": table_rows,
    }
    if table_rows_errors:
        observation["table_rows_errors"] = table_rows_errors
    if table_counts_errors:
        observation["table_counts_errors"] = table_counts_errors
    return observation


def _cursor_managed_state_observation(root: Path, session_id: str) -> list[dict[str, Any]]:
    """Retain only identity fields from the reservation and binding probes."""

    observations: list[dict[str, Any]] = []
    for directory in (root / "launch-reservations", root / "binding-probes"):
        path = directory / f"{session_id}.json"
        try:
            payload = _read_json(path)
        except (OSError, json.JSONDecodeError):
            continue
        observations.append(
            {
                "path": str(path),
                "fields": {
                    key: payload.get(key)
                    for key in (
                        "schema_version",
                        "provider",
                        "status",
                        "session_id",
                        "conversation_uuid",
                        "launch_id",
                        "run_id",
                        "owner_pid",
                        "owner_start_time",
                    )
                    if key in payload
                },
            }
        )
    return observations


def _cursor_projection_diagnostics(
    *,
    environment: dict[str, str],
    state: dict[str, Any],
    marker: str,
    engine_db_path: Path,
    phase: str,
) -> dict[str, Any]:
    """Capture the minimum evidence needed to locate a Cursor projection gap."""

    provider_session_id = str(state.get("provider_session_id") or "").strip()
    home = Path(str(environment.get("HOME") or "")).expanduser()
    cursor_home = Path(str(environment.get("CURSOR_HOME") or home / ".cursor")).expanduser()
    longhouse_home = Path(str(environment.get("LONGHOUSE_HOME") or home / ".longhouse")).expanduser()
    roots = (cursor_home / "chats", cursor_home / "projects", home / ".config" / "cursor" / "chats")
    files: list[dict[str, Any]] = []
    seen: set[Path] = set()
    for root in roots:
        if not root.is_dir():
            continue
        try:
            candidates = list(root.rglob("store.db")) + [path for path in root.rglob("*.jsonl") if "agent-transcripts" in path.parts]
        except OSError:
            continue
        for path in candidates:
            if path in seen:
                continue
            seen.add(path)
            if provider_session_id and provider_session_id not in str(path):
                if path.name == "store.db":
                    try:
                        connection = open_readonly(path, timeout=0.5)
                        try:
                            row = connection.execute("SELECT value FROM meta WHERE key = '0'").fetchone()
                        finally:
                            connection.close()
                    except sqlite3.Error:
                        row = None
                    if not row:
                        continue
                else:
                    continue
            if path.name == "store.db":
                files.append(_cursor_sqlite_observation(path, marker=marker))
                # SQLite may leave the newest committed pages in an active
                # WAL. Retain a metadata-only observation of that sidecar so
                # a missing marker in the main file is not misread as proof
                # that Cursor never persisted it.
                wal_path = path.with_name(f"{path.name}-wal")
                if wal_path.is_file():
                    wal_observation = _cursor_file_observation(wal_path, marker=marker)
                    wal_observation["kind"] = "store_db_wal"
                    files.append(wal_observation)
            else:
                observation = _cursor_file_observation(path, marker=marker)
                observation["kind"] = "agent_transcript"
                files.append(observation)
    return {
        "schema": "cursor_projection_diagnostics.v3",
        "phase": phase,
        "captured_at": now(),
        "provider": "cursor",
        "session_id": state.get("session_id"),
        "provider_session_id": provider_session_id,
        "marker": marker,
        "files": files,
        "managed_state": _cursor_managed_state_observation(
            longhouse_home / "managed-local" / "cursor-helm",
            str(state.get("session_id") or ""),
        ),
        "engine_db": _cursor_engine_db_observation(engine_db_path),
    }


def secret_scan(root: Path, secrets: list[str]) -> list[str]:
    found = []
    encoded = [secret.encode() for secret in secrets if secret]
    for path in root.rglob("*"):
        if not path.is_file() or path.name == "result.json":
            continue
        data = path.read_bytes()
        replaced = data
        for secret in encoded:
            replaced = replaced.replace(secret, b"<redacted>")
        if replaced != data:
            path.write_bytes(replaced)
            found.append(path.relative_to(root).as_posix())
    return found


def isolated_provider_home() -> Path:
    """Require the factory to provide a disposable provider profile."""

    raw_home = os.environ.get("HOME", "").strip()
    home = Path(raw_home)
    if os.environ.get(QUALIFICATION_SANDBOX_ENV) not in {QUALIFICATION_SANDBOX_PROFILE, PROVE_SCRATCH_SANDBOX_PROFILE}:
        raise RuntimeError("native Resume producer requires the qualification sandbox")
    if os.environ.get(QUALIFICATION_HOME_ENV) != raw_home:
        raise RuntimeError("native Resume producer HOME is not bound to the qualification sandbox")
    try:
        normal_home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    except KeyError:
        normal_home = None
    if home in {Path("/root"), Path("/home")} or home == normal_home:
        raise RuntimeError("native Resume producer requires an isolated provider HOME")
    if not home.is_absolute() or not home.is_dir():
        raise RuntimeError("native Resume producer HOME is missing or unavailable")
    return home
