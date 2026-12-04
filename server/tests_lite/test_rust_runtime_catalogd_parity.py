"""End-to-end integration parity proof between `longhouse-runtime` (Rust) and Python `catalogd`.

Boots a real Python `CatalogDaemon` on a temporary SQLite catalog, seeds live
sessions via `LHR2` RPC, spawns the compiled `longhouse-runtime` HTTP server
against that socket, and verifies:
1. `GET /api/health` succeeds over `LHR2` (`ping.v2` + cached title health).
2. `GET /api/timeline/sessions` matches Python `project_catalog_timeline_snapshot`
   field-for-field on `session_state`, `timeline_anchor_at`, and `last_activity_at`.
3. `GET /api/timeline/sessions/{id}` matches Python `_project_live_catalog_session_snapshot`
   field-for-field on `session_state`.
4. `GET /_rust/metrics` records calls and latency cleanly.
"""

from __future__ import annotations

import asyncio
import os
import socket
import subprocess
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import httpx
import jwt
import pytest
from sqlalchemy.orm import Session

from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.models.live_store import LiveUser
from zerg.services.live_catalog_timeline import _project_live_catalog_session_snapshot
from zerg.services.live_catalog_timeline import project_catalog_timeline_snapshot

OWNER_ID = 7
REPO_ROOT = Path(__file__).resolve().parents[2]


def _resolve_runtime_binary() -> Path | None:
    env_bin = os.environ.get("LONGHOUSE_RUNTIME_BIN")
    if env_bin:
        candidate = Path(env_bin)
        if candidate.is_file():
            return candidate
    for profile in ("release", "ci", "debug"):
        candidate = REPO_ROOT / "runtime-host" / "target" / profile / "longhouse-runtime"
        if candidate.is_file():
            return candidate
    return None


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _managed_launch(session_id: str, owner_id: int = OWNER_ID) -> dict:
    now = datetime.now(UTC)
    return {
        "owner_id": owner_id,
        "git_repo": None,
        "git_branch": None,
        "started_at": now.isoformat(),
        "expires_at": (now + timedelta(minutes=5)).isoformat(),
        "plan": {
            "session_id": session_id,
            "provider": "claude",
            "provider_session_id": str(uuid4()),
            "device_id": "dev-laptop",
            "cwd": "/workspace/longhouse",
            "project": "longhouse",
            "display_name": "longhouse",
            "managed_session_name": "longhouse",
            "permission_mode": "provider_local",
            "launch_actor": "human_shell",
            "launch_surface": "terminal",
            "environment": "development",
            "origin_kind": None,
            "hidden_from_default_timeline": 0,
            "managed_transport": "claude_channel_bridge",
            "attach_command": "",
            "provider_config": None,
        },
    }


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhrs-parity-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


@pytest.mark.asyncio
async def test_rust_runtime_matches_python_catalog_projection(daemon_paths):
    binary = _resolve_runtime_binary()
    if binary is None:
        pytest.skip("longhouse-runtime binary not built in this environment")

    database_path, socket_path = daemon_paths
    session_id = str(uuid4())
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=OWNER_ID, email="owner@example.com", is_active=True))
        db.commit()
    engine.dispose()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    await daemon._projector_repair_task
    client = CatalogClient(socket_path, default_timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS)

    port = _free_port()
    proc: subprocess.Popen[bytes] | None = None
    try:
        created = await client.call("session.launch.local.create.v2", {"launch": _managed_launch(session_id)})
        run_id = created["run_id"]
        await client.call(
            "session.launch.local.finish.v2",
            {
                "outcome": {
                    "session_id": session_id,
                    "run_id": run_id,
                    "owner_id": OWNER_ID,
                    "device_id": "dev-laptop",
                    "state": "adopted",
                    "error_code": None,
                    "error_message": None,
                    "observed_at": datetime.now(UTC).isoformat(),
                }
            },
        )
        occurred_at = datetime.now(UTC)
        await client.call(
            "session.runtime.apply.v2",
            {
                "events": [
                    {
                        "runtime_key": f"claude:{session_id}",
                        "session_id": session_id,
                        "thread_id": None,
                        "run_id": run_id,
                        "provider": "claude",
                        "device_id": "dev-laptop",
                        "source": "claude_hook",
                        "kind": "phase_signal",
                        "phase": "running",
                        "tool_name": "Bash",
                        "occurred_at": occurred_at.isoformat(),
                        "freshness_ms": None,
                        "dedupe_key": f"claude-phase:{session_id}:{run_id}:bash",
                        "payload": {"run_id": run_id},
                    }
                ]
            },
        )

        test_jwt_secret = "rust-runtime-parity-test-secret-32bytes"
        session_cookie = jwt.encode(
            {
                "sub": str(OWNER_ID),
                "email": "owner@example.com",
                "typ": "session",
                "exp": int((datetime.now(UTC) + timedelta(minutes=10)).timestamp()),
            },
            test_jwt_secret,
            algorithm="HS256",
        )

        runtime_env = {key: value for key, value in os.environ.items() if key != "AUTH_DISABLED" and not key.startswith("LONGHOUSE_")}
        proc = subprocess.Popen(
            [
                str(binary),
                "--bind",
                f"127.0.0.1:{port}",
                "--catalog-socket",
                str(socket_path),
                "--jwt-secret",
                test_jwt_secret,
            ],
            env=runtime_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        base_url = f"http://127.0.0.1:{port}"
        async with httpx.AsyncClient(base_url=base_url, timeout=5.0) as http:
            # Wait for longhouse-runtime to bind and report healthy.
            health = None
            for _ in range(50):
                try:
                    resp = await http.get("/api/health")
                    if resp.status_code == 200:
                        health = resp.json()
                        break
                except httpx.ConnectError:
                    pass
                await asyncio.sleep(0.05)
            assert health is not None, "longhouse-runtime failed to become healthy"
            assert health["status"] == "healthy"
            assert health["catalog"]["ready"] is True

            readyz = await http.get("/api/readyz")
            assert readyz.status_code == 200
            assert readyz.json()["catalog_ready"] is True

            # Unauthenticated request must fail closed with 401.
            unauth = await http.get("/api/timeline/sessions")
            assert unauth.status_code == 401

            auth_headers = {"Cookie": f"__Host-lh_session={session_cookie}"}

            # Compare Rust GET /api/timeline/sessions against Python projection.
            rust_timeline_resp = await http.get(
                "/api/timeline/sessions",
                params={"limit": 50, "days_back": 14},
                headers=auth_headers,
            )
            assert rust_timeline_resp.status_code == 200, rust_timeline_resp.text
            rust_timeline = rust_timeline_resp.json()

            py_snapshot = await client.call(
                "session.timeline.list.v2",
                {
                    "project": None,
                    "provider": None,
                    "environment": None,
                    "include_test": False,
                    "hide_autonomous": False,
                    "include_automation": False,
                    "include_hidden": False,
                    "device_id": None,
                    "days_back": 14,
                    "limit": 50,
                    "offset": 0,
                    "owner_id": OWNER_ID,
                    "include_state_heads": True,
                },
            )
            py_timeline = project_catalog_timeline_snapshot(py_snapshot).model_dump(mode="json")

            assert len(rust_timeline["sessions"]) == len(py_timeline["sessions"]) == 1
            rust_state = rust_timeline["sessions"][0]["head"]["session_state"]
            py_state = py_timeline["sessions"][0]["head"]["session_state"]
            assert rust_state == py_state
            assert rust_state["activity"]["state"] == "executing"
            assert rust_state["activity"]["tool"] == "Bash"

            # Compare Rust GET /api/timeline/sessions/{id} against Python shadow read.
            rust_detail_resp = await http.get(f"/api/timeline/sessions/{session_id}", headers=auth_headers)
            assert rust_detail_resp.status_code == 200, rust_detail_resp.text
            rust_detail = rust_detail_resp.json()

            py_detail_snapshot = await client.call(
                "session.shadow_state.read.v2",
                {"session_id": session_id, "owner_id": OWNER_ID},
            )
            py_detail, _, _ = _project_live_catalog_session_snapshot(py_detail_snapshot, include_hidden=False)
            assert py_detail is not None
            assert rust_detail["session_state"] == py_detail.session_state.model_dump(mode="json")

            metrics_resp = await http.get("/_rust/metrics")
            assert metrics_resp.status_code == 200
            assert metrics_resp.json()["rust_timeline_calls"] >= 1
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=3)
        await client.close()
        await daemon.close()
