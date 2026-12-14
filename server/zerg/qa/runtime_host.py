"""Verifier-owned Runtime Host child process.

Scenarios that judge the product start the pure-Rust Runtime Host
(``longhouse-server serve``) as a child with auth off and an isolated data root,
then talk to it over HTTP. The verifier never imports the product code it judges.
"""

from __future__ import annotations

import base64
import os
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from collections.abc import Mapping
from collections.abc import Sequence
from pathlib import Path

import httpx

from zerg.provider_contract.catalogd_process import _find_rust_catalogd_binary
from zerg.qa.repo_root import default_repo_root


def find_longhouse_server_binary(repo_root: Path | None = None) -> Path:
    """Locate the compiled pure-Rust ``longhouse-server`` binary."""

    explicit = os.environ.get("LONGHOUSE_SERVER_BIN", "").strip()
    if explicit:
        candidate = Path(explicit)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
        raise RuntimeError(f"LONGHOUSE_SERVER_BIN is set to '{explicit}', which does not exist or is not executable")

    root = repo_root or default_repo_root()
    candidates = (
        root / "runtime-host" / "target" / "ci-test" / "longhouse-server",
        Path("/work/.build/runtime-host-target/ci-test/longhouse-server"),
        root / "runtime-host" / "target" / "release" / "longhouse-server",
        root / "runtime-host" / "target" / "debug" / "longhouse-server",
        Path("/usr/local/bin/longhouse-server"),
    )
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate

    on_path = shutil.which("longhouse-server")
    if on_path:
        return Path(on_path)

    checked = "\n".join(f"  - {candidate}" for candidate in candidates)
    raise RuntimeError(f"Rust longhouse-server binary not found. Checked:\n{checked}\nBuild runtime-host or set LONGHOUSE_SERVER_BIN.")


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", 0))
        return int(listener.getsockname()[1])


def ephemeral_fernet_secret() -> str:
    """Return one process-local encryption key for a hermetic Runtime Host."""

    return base64.urlsafe_b64encode(os.urandom(32)).decode("ascii")


class RuntimeHost:
    """One isolated Runtime Host child, owned and stopped by the caller."""

    def __init__(
        self,
        *,
        repo_root: Path,
        root: Path,
        instance_id: str,
        extra_env: Mapping[str, str] | None = None,
        drop_env: Sequence[str] = (),
        database_name: str = "runtime-live.db",
    ) -> None:
        self.repo_root = repo_root
        self.root = root
        self.instance_id = instance_id
        self.port = free_port()
        self.api_url = f"http://127.0.0.1:{self.port}"
        self.database_path = root / database_name
        self.log_path = root / "runtime.log"
        self.catalogd_log_path = root / "catalogd.log"
        self.extra_env = dict(extra_env or {})
        self.drop_env = tuple(drop_env)
        self.process: subprocess.Popen[bytes] | None = None
        self._catalogd_process: subprocess.Popen[bytes] | None = None
        self._log_stream = None
        self._catalogd_log_stream = None
        self._catalogd_socket_path: Path | None = None
        self._socket_scratch_dir: Path | None = None

    def _child_environment(self) -> dict[str, str]:
        data_dir = self.root / "data"
        objects_root = data_dir / "objects-v2"
        objects_root.mkdir(parents=True, exist_ok=True)
        environment = dict(os.environ)
        # The verifier owns every Runtime Host dependency. Never borrow a host
        # or factory credential: inherited values make the check non-hermetic
        # and can leak a durable secret into a child that needs only an
        # ephemeral encryption key.
        environment.pop("FERNET_SECRET", None)
        environment.update(
            {
                "DATABASE_URL": f"sqlite:///{self.database_path}",
                "FERNET_SECRET": ephemeral_fernet_secret(),
                "TESTING": "1",
                "AUTH_DISABLED": "1",
                "SINGLE_TENANT": "1",
                "INSTANCE_ID": self.instance_id,
                "DATA_DIR": str(data_dir),
                "LONGHOUSE_DATA_DIR": str(data_dir),
                "LONGHOUSE_OBJECTS_ROOT": str(objects_root),
                "LONGHOUSE_HOME": str(self.root / "home"),
                "LONGHOUSE_STORAGE_V2_ROOT": str(self.root / "storage-v2"),
                "MODELS_CONFIG_PATH": str(self.repo_root / "config" / "models.json"),
                "LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED": "1",
                "E2E_LOG_SUPPRESS": "0",
                "LOG_LEVEL": "INFO",
            }
        )
        environment.update(self.extra_env)
        for name in self.drop_env:
            environment.pop(name, None)
        return environment

    def start(self) -> None:
        if self.process is not None:
            raise RuntimeError("Runtime Host is already running")
        executable = find_longhouse_server_binary(self.repo_root)
        catalogd_bin = _find_rust_catalogd_binary(self.repo_root / "server")
        environment = self._child_environment()
        self.database_path.parent.mkdir(parents=True, exist_ok=True)
        candidate_sock = self.root / "catalogd.sock"
        if len(str(candidate_sock).encode("utf-8")) <= 96:
            sock_path = candidate_sock
        else:
            self._socket_scratch_dir = Path(tempfile.mkdtemp(prefix="lh-rh-", dir="/tmp"))
            sock_path = self._socket_scratch_dir / "catalogd.sock"
        self._catalogd_socket_path = sock_path
        self._catalogd_log_stream = self.catalogd_log_path.open("ab")
        self._catalogd_process = subprocess.Popen(
            [
                str(catalogd_bin),
                "--writer",
                "--database",
                str(self.database_path),
                "--socket",
                str(sock_path),
            ],
            cwd=self.repo_root,
            env=environment,
            stdin=subprocess.DEVNULL,
            stdout=self._catalogd_log_stream,
            stderr=subprocess.STDOUT,
        )
        cat_deadline = time.monotonic() + 30
        cat_ready = False
        while time.monotonic() < cat_deadline:
            if self._catalogd_process.poll() is not None:
                self.stop()
                raise RuntimeError(f"longhouse-catalogd exited during startup with {self._catalogd_process}")
            if sock_path.exists():
                try:
                    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
                        conn.settimeout(1.0)
                        conn.connect(str(sock_path))
                    cat_ready = True
                    break
                except OSError:
                    pass
            time.sleep(0.05)
        if not cat_ready:
            self.stop()
            raise TimeoutError("longhouse-catalogd socket did not become ready")

        search_db = self.database_path.with_name("search.db")
        objects_root = Path(environment["LONGHOUSE_OBJECTS_ROOT"])
        self._log_stream = self.log_path.open("ab")
        self.process = subprocess.Popen(
            [
                str(executable),
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                str(self.port),
                "--catalog-socket",
                str(sock_path),
                "--search-database",
                str(search_db),
                "--objects-root",
                str(objects_root),
            ],
            cwd=self.repo_root,
            env=environment,
            stdin=subprocess.DEVNULL,
            stdout=self._log_stream,
            stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 45
        # One client for the whole poll: a bare httpx.get builds a new client, and with it a TLS context
        # that loads the CA bundle (about 30 ms of CPU), on every 0.1 s poll of a plain-HTTP local port.
        with httpx.Client(timeout=1) as client:
            while time.monotonic() < deadline:
                if self.process.poll() is not None:
                    code = self.process.returncode
                    self.stop()
                    tail = ""
                    if self.log_path.is_file():
                        tail = self.log_path.read_text(encoding="utf-8", errors="replace")[-1000:].strip()
                    detail = f"\n{tail}" if tail else ""
                    raise RuntimeError(f"Runtime Host exited during startup with {code}{detail}")
                try:
                    response = client.get(f"{self.api_url}/api/health")
                    if response.status_code < 500:
                        return
                except httpx.HTTPError:
                    pass
                time.sleep(0.1)
        self.stop()
        raise TimeoutError("Runtime Host did not become reachable")

    def stop(self) -> int | None:
        returncode: int | None = None
        process = self.process
        if process is not None:
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
            returncode = process.returncode
            self.process = None
        if self._log_stream is not None:
            self._log_stream.close()
            self._log_stream = None
        cat = self._catalogd_process
        if cat is not None:
            if cat.poll() is None:
                cat.send_signal(signal.SIGTERM)
                try:
                    cat.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    cat.kill()
                    cat.wait(timeout=5)
            self._catalogd_process = None
        if self._catalogd_log_stream is not None:
            self._catalogd_log_stream.close()
            self._catalogd_log_stream = None
        if self._socket_scratch_dir is not None:
            shutil.rmtree(self._socket_scratch_dir, ignore_errors=True)
            self._socket_scratch_dir = None
        return returncode

    def catalogd_socket(self, *, timeout_seconds: float = 60.0) -> Path:
        """Wait for the host's own catalogd socket and return its path.

        Keep ``root`` short (under /tmp): a Unix socket path is limited to 104 bytes.
        """

        deadline = time.monotonic() + timeout_seconds
        while time.monotonic() < deadline:
            if self._catalogd_socket_path is not None and self._catalogd_socket_path.exists():
                return self._catalogd_socket_path
            found = next(iter(self.root.rglob("catalogd.sock")), None)
            if found is not None:
                return found
            time.sleep(0.1)
        raise TimeoutError("Runtime Host catalogd socket did not appear")

    def __enter__(self) -> RuntimeHost:
        self.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self.stop()
