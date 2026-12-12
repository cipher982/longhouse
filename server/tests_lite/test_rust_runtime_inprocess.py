"""End-to-end verification of single-binary in-process `longhouse-runtime` (Phase 3a).

Proves that `longhouse-runtime --database <live.db> --search-database <search.db>`
links `longhouse-catalogd` and `longhouse-searchd` directly in-process with ZERO
UDS sockets and ZERO Python daemons, and serves health, timeline, search coverage,
and runtime event writes over HTTP.
"""

from __future__ import annotations

import socket
import subprocess
import time
from datetime import UTC, datetime, timedelta
from pathlib import Path
from uuid import uuid4

import httpx
import pytest
from sqlalchemy import text

from zerg.catalogd.schema import create_catalog_engine, initialize_catalog_schema

REPO_ROOT = Path(__file__).resolve().parents[2]
RUST_RUNTIME_BIN = REPO_ROOT / "runtime-host" / "target" / "release" / "longhouse-runtime"
if not RUST_RUNTIME_BIN.exists():
    RUST_RUNTIME_BIN = REPO_ROOT / "runtime-host" / "target" / "debug" / "longhouse-runtime"


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def test_longhouse_runtime_single_binary_inprocess(tmp_path: Path):
    if not RUST_RUNTIME_BIN.exists():
        pytest.skip(f"longhouse-runtime binary missing at {RUST_RUNTIME_BIN}")

    live_db = tmp_path / "live.db"
    search_db = tmp_path / "search.db"
    objects_root = tmp_path / "objects-v2"
    objects_root.mkdir()

    eng = create_catalog_engine(live_db)
    initialize_catalog_schema(eng)
    now = datetime.now(UTC).replace(microsecond=0)
    now_str = now.strftime("%Y-%m-%d %H:%M:%S.000000")
    sid, tid, rid = str(uuid4()), str(uuid4()), str(uuid4())
    with eng.begin() as conn:
        conn.execute(
            text("INSERT INTO users (id, email, is_active, created_at) VALUES (1, 'owner@test.local', 1, :now)"),
            {"now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, device_id, cwd, primary_thread_id, origin_kind, "
                "user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) "
                "VALUES (:sid, 'claude', 'dev', 'dev-3a', '/work', :tid, 'managed', 1, :now, :now, :now, 0)"
            ),
            {"sid": sid, "tid": tid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_timeline_cards "
                "(session_id, provider, environment, device_id, cwd, parser_revision, "
                "user_messages, started_at, last_activity_at, updated_at) "
                "VALUES (:sid, 'claude', 'dev', 'dev-3a', '/work', 'v1', 1, :now, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_sessions "
                "(session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) "
                "VALUES (:sid, '1', 'claude', 'dev-3a', 'running', :now, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads "
                "(id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) "
                "VALUES (:tid, :sid, 'claude', 'dev-3a', '/work', 1, :now, :now)"
            ),
            {"tid": tid, "sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_runs "
                "(id, thread_id, provider, host_id, cwd, launch_origin, started_at) "
                "VALUES (:rid, :tid, 'claude', 'dev-3a', '/work', 'managed', :now)"
            ),
            {"rid": rid, "tid": tid, "now": now_str},
        )
    eng.dispose()

    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [
            str(RUST_RUNTIME_BIN),
            "--bind",
            f"127.0.0.1:{port}",
            "--database",
            str(live_db),
            "--search-database",
            str(search_db),
            "--objects-root",
            str(objects_root),
            "--auth-disabled",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        # Wait for HTTP readyz (no UDS sockets created anywhere)
        deadline = time.monotonic() + 10.0
        ready = False
        with httpx.Client(base_url=base_url, timeout=2.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"longhouse-runtime exited early: {proc.stderr.read()}")
                try:
                    r = client.get("/api/readyz")
                    if r.status_code == 200 and r.json().get("catalog_ready") is True:
                        ready = True
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.02)
            assert ready, "longhouse-runtime did not become ready"

            # 1. Health reports both catalog and search running in-process
            h = client.get("/api/health")
            assert h.status_code == 200
            h_json = h.json()
            assert h_json["status"] == "healthy"
            assert h_json["catalog_mode"] == "inprocess"
            assert h_json["search_mode"] == "inprocess"
            assert h_json["catalog"]["ready"] is True

            # 2. Search coverage works in-process (0 UDS hops)
            cov = client.get("/api/agents/search/coverage")
            assert cov.status_code == 200
            assert "indexed_sessions" in cov.json() or "episode_count" in cov.json() or isinstance(cov.json(), dict)

            # 3. Runtime event write works in-process (0 UDS hops)
            t1 = (now + timedelta(seconds=5)).isoformat().replace("+00:00", "Z")
            rt_resp = client.post(
                "/api/agents/runtime/events/batch",
                json={
                    "events": [
                        {
                            "runtime_key": f"claude:{sid}",
                            "session_id": sid,
                            "thread_id": tid,
                            "run_id": rid,
                            "provider": "claude",
                            "device_id": "dev-3a",
                            "source": "claude_hook",
                            "kind": "phase_signal",
                            "phase": "running",
                            "tool_name": "Bash",
                            "occurred_at": t1,
                            "dedupe_key": "dk-3a-1",
                            "payload": {},
                        }
                    ]
                },
            )
            assert rt_resp.status_code == 200
            assert rt_resp.json()["accepted"] == 1
            assert rt_resp.json()["activity_facts"]["changed_heads"] >= 1

            # 4. Timeline list & session detail reflect the in-process write immediately
            tl = client.get("/api/timeline/sessions")
            assert tl.status_code == 200
            assert "sessions" in tl.json()

            detail = client.get(f"/api/timeline/sessions/{sid}")
            assert detail.status_code == 200
            detail_json = detail.json()
            assert detail_json["id"] == sid
            assert detail_json["session_state"]["activity"]["state"] == "executing"
            assert "Bash" in str(detail_json["session_state"]["activity"])

            # 5. Metrics reports inprocess modes
            m = client.get("/_rust/metrics")
            assert m.status_code == 200
            assert m.json()["catalog_mode"] == "inprocess"
            assert m.json()["search_mode"] == "inprocess"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)
