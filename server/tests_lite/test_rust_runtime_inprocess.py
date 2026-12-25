"""End-to-end verification of the pure-Rust Runtime Host binaries.

Proves that `longhouse-server` links `longhouse-catalogd`
and `longhouse-searchd` directly in-process with ZERO UDS sockets and ZERO
Python Runtime Host modules, serving health, timeline, search, worklog, recall,
presence, SSE streams, and control WebSocket over HTTP.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import os
import re
import shutil
import socket
import sqlite3
import struct
import subprocess
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from uuid import UUID
from uuid import uuid4

import httpx
import pytest
import websockets

REPO_ROOT = Path(__file__).resolve().parents[2]
_LHR2_MAGIC = b"LHR2"
_LHR2_HEADER_BYTES = len(_LHR2_MAGIC) + 4
_OBJECT_SET_DOMAIN = b"longhouse-search-object-set-v1\x00"
_PACK_INDEX_SCHEMA = """
CREATE TABLE blocks(id INTEGER PRIMARY KEY,data BLOB NOT NULL);
CREATE TABLE files(kind TEXT,digest BLOB,size INTEGER,level INTEGER,address INTEGER,path TEXT);
"""


def _resolve_bin(env_var: str, bin_name: str) -> Path:
    explicit = os.environ.get(env_var, "").strip()
    if explicit:
        return Path(explicit)
    for profile in ("release", "debug", "ci-test"):
        candidate = REPO_ROOT / "runtime-host" / "target" / profile / bin_name
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    return REPO_ROOT / "runtime-host" / "target" / "debug" / bin_name


def _server_bin() -> Path:
    return _resolve_bin("LONGHOUSE_SERVER_BIN", "longhouse-server")


def _runtime_bin() -> Path:
    return _resolve_bin("LONGHOUSE_RUNTIME_BIN", "longhouse-server")


def _catalogd_bin() -> Path:
    return _resolve_bin("LONGHOUSE_CATALOGD_BIN", "longhouse-catalogd")


def _searchd_bin() -> Path:
    return _resolve_bin("LONGHOUSE_SEARCHD_BIN", "longhouse-searchd")


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _object_set_hash(object_ids: list[str]) -> str:
    return hashlib.sha256(_OBJECT_SET_DOMAIN + "".join(sorted(object_ids)).encode("ascii")).hexdigest()


def _encode_lhr2_request(method: str, params: dict[str, Any] | None = None, *, req_id: str | None = None) -> bytes:
    wire = {
        "v": 2,
        "id": req_id or uuid4().hex,
        "method": method,
        "deadline_mono_ns": str(time.monotonic_ns() + 30_000_000_000),
        "params": params or {},
    }
    payload = json.dumps(wire, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode("utf-8")
    return _LHR2_MAGIC + struct.pack(">I", len(payload)) + payload


async def _lhr2_call(sock_path: Path, method: str, params: dict[str, Any] | None = None, *, timeout: float = 5.0) -> dict[str, Any]:
    reader, writer = await asyncio.wait_for(asyncio.open_unix_connection(str(sock_path)), timeout=timeout)
    try:
        writer.write(_encode_lhr2_request(method, params))
        await asyncio.wait_for(writer.drain(), timeout=timeout)
        header = await asyncio.wait_for(reader.readexactly(_LHR2_HEADER_BYTES), timeout=timeout)
        assert header[: len(_LHR2_MAGIC)] == _LHR2_MAGIC
        payload_len = struct.unpack(">I", header[len(_LHR2_MAGIC) :])[0]
        raw = await asyncio.wait_for(reader.readexactly(payload_len), timeout=timeout)
        msg = json.loads(raw.decode("utf-8"))
        if "error" in msg and msg["error"] is not None:
            raise RuntimeError(f"LHR2 RPC error for {method}: {msg['error']}")
        result = msg.get("result")
        return result if isinstance(result, dict) else {}
    finally:
        writer.close()
        await writer.wait_closed()


def _init_catalog_db(db_path: Path) -> None:
    server_bin = _server_bin()
    if not server_bin.is_file():
        pytest.skip(f"longhouse-server binary missing at {server_bin}")
    res = subprocess.run(
        [str(server_bin), "migrate", "--database", str(db_path), "--json"],
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert res.returncode == 0, f"longhouse-server migrate failed: stdout={res.stdout}\nstderr={res.stderr}"


def test_longhouse_runtime_single_binary_inprocess(tmp_path: Path):
    rust_bin = _runtime_bin()
    if not rust_bin.exists():
        pytest.skip(f"longhouse-server binary missing at {rust_bin}")

    live_db = tmp_path / "live.db"
    search_db = tmp_path / "search.db"
    objects_root = tmp_path / "objects-v2"
    objects_root.mkdir()

    _init_catalog_db(live_db)
    now = datetime.now(UTC).replace(microsecond=0)
    now_str = now.strftime("%Y-%m-%d %H:%M:%S.000000")
    sid, tid, rid = str(uuid4()), str(uuid4()), str(uuid4())
    with sqlite3.connect(live_db) as conn:
        conn.execute(
            "INSERT INTO users (id, email, is_active, created_at) VALUES (1, 'owner@test.local', 1, ?)",
            (now_str,),
        )
        conn.execute(
            "INSERT INTO sessions "
            "(session_id, tenant_id, owner_id, provider, machine_id, cwd, "
            "started_at, last_activity_at, commit_seq, created_at, updated_at) "
            "VALUES (?, 'default', '1', 'claude', 'dev-3a', '/work', ?, ?, 1, ?, ?)",
            (sid, now_str, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_session_catalog "
            "(session_id, provider, environment, device_id, cwd, primary_thread_id, origin_kind, "
            "user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) "
            "VALUES (?, 'claude', 'dev', 'dev-3a', '/work', ?, 'managed', 1, ?, ?, ?, 0)",
            (sid, tid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_timeline_cards "
            "(session_id, provider, environment, device_id, cwd, parser_revision, "
            "user_messages, started_at, last_activity_at, updated_at) "
            "VALUES (?, 'claude', 'dev', 'dev-3a', '/work', 'v1', 1, ?, ?, ?)",
            (sid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_sessions "
            "(session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) "
            "VALUES (?, '1', 'claude', 'dev-3a', 'running', ?, ?, ?)",
            (sid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_session_threads "
            "(id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) "
            "VALUES (?, ?, 'claude', 'dev-3a', '/work', 1, ?, ?)",
            (tid, sid, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_session_runs "
            "(id, thread_id, provider, host_id, cwd, launch_origin, started_at) "
            "VALUES (?, ?, 'claude', 'dev-3a', '/work', 'managed', ?)",
            (rid, tid, now_str),
        )
        conn.commit()

    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [
            str(rust_bin),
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
        deadline = time.monotonic() + 10.0
        ready = False
        with httpx.Client(base_url=base_url, timeout=2.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    err = proc.stderr.read() if proc.stderr else ""
                    raise RuntimeError(f"longhouse-server exited early: {err}")
                try:
                    r = client.get("/api/readyz")
                    if r.status_code == 200 and r.json().get("status") == "ok":
                        ready = True
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.02)
            assert ready, "longhouse-server did not become ready"

            # 1. Health reports both catalog and search running in-process
            h = client.get("/api/health")
            assert h.status_code == 200
            h_json = h.json()
            assert h_json["status"] == "healthy"
            assert h_json["checks"]["database"]["mode"] == "inprocess"
            assert h_json["checks"]["search"]["mode"] == "inprocess"
            assert h_json["checks"]["catalogd"]["ready"] is True

            # 2. Search coverage works in-process (0 UDS hops)
            cov = client.get("/api/agents/search/coverage")
            assert cov.status_code == 200
            assert isinstance(cov.json(), dict)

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
            assert rt_resp.json() == {
                "accepted": 1,
                "duplicates": 0,
                "updated_runtime_keys": [f"claude:{sid}"],
                "ignored": 0,
            }

            # 3b. Subagents returns exact SessionSubagentsResponse shape + 404 on unknown UUID + 422 on non-UUID
            sub_resp = client.get(f"/api/agents/sessions/{sid}/subagents")
            assert sub_resp.status_code == 200
            assert sub_resp.json() == {"session_id": sid, "children": [], "child_references": []}
            assert client.get(f"/api/agents/sessions/{uuid4()}/subagents").status_code == 404
            assert client.get("/api/agents/sessions/not-a-uuid/subagents").status_code == 422

            # Empty runtime batch -> 422
            assert client.post("/api/agents/runtime/events/batch", json={"events": []}).status_code == 422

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

            # State diagnostics serve the state facts flat under `shadow`: Terminal Truth
            # and the QA producers read `shadow.control.actions.send_input` and `shadow.activity`.
            diag = client.get(f"/api/agents/sessions/{sid}/state-diagnostics")
            assert diag.status_code == 200
            diag_json = diag.json()
            assert diag_json["served_path"] == "canonical_session_detail"
            shadow = diag_json["shadow"]
            assert "session_state" not in shadow
            assert shadow["activity"] == detail_json["session_state"]["activity"]
            assert shadow["control"] == detail_json["session_state"]["control"]
            assert shadow["mode"] == detail_json["session_state"]["mode"]
            # The winning head's coordinate: the QA producers bind a Helm launch to it.
            assert shadow["fact_sources"]["activity"]["family"] == "activity"
            assert shadow["fact_sources"]["activity"]["subject_key"] == f"run:{rid}"
            assert diag_json["explain"]["fact_sources"] == shadow["fact_sources"]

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


def test_longhouse_runtime_device_token_auth_inprocess(tmp_path: Path):
    """Verify X-Agents-Token device-token resolution (with 10s cache) in-process without --auth-disabled."""
    rust_bin = _runtime_bin()
    if not rust_bin.exists():
        pytest.skip(f"longhouse-server binary missing at {rust_bin}")

    live_db = tmp_path / "live_auth.db"
    search_db = tmp_path / "search_auth.db"
    objects_root = tmp_path / "objects-v2"
    objects_root.mkdir()

    raw_token = "zdt_test_secret_token_phase3b_12345"
    token_hash = hashlib.sha256(raw_token.encode()).hexdigest()

    _init_catalog_db(live_db)
    now = datetime.now(UTC).replace(microsecond=0)
    now_str = now.strftime("%Y-%m-%d %H:%M:%S.000000")
    sid, tid, rid = str(uuid4()), str(uuid4()), str(uuid4())
    with sqlite3.connect(live_db) as conn:
        conn.execute(
            "INSERT INTO users (id, email, is_active, created_at) VALUES (1, 'owner@test.local', 1, ?)",
            (now_str,),
        )
        conn.execute(
            "INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES (?, 1, 'dev-auth', ?, ?)",
            (str(uuid4()), token_hash, now_str),
        )
        conn.execute(
            "INSERT INTO sessions "
            "(session_id, tenant_id, owner_id, provider, environment, machine_id, cwd, "
            "user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) "
            "VALUES (?, 'default', '1', 'claude', 'dev', 'dev-auth', '/work', 1, ?, ?, 1, ?, ?)",
            (sid, now_str, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_session_catalog "
            "(session_id, provider, environment, device_id, cwd, primary_thread_id, origin_kind, "
            "user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) "
            "VALUES (?, 'claude', 'dev', 'dev-auth', '/work', ?, 'managed', 1, ?, ?, ?, 0)",
            (sid, tid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_timeline_cards "
            "(session_id, provider, environment, device_id, cwd, parser_revision, "
            "user_messages, started_at, last_activity_at, updated_at) "
            "VALUES (?, 'claude', 'dev', 'dev-auth', '/work', 'v1', 1, ?, ?, ?)",
            (sid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_sessions "
            "(session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) "
            "VALUES (?, '1', 'claude', 'dev-auth', 'running', ?, ?, ?)",
            (sid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_session_threads "
            "(id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) "
            "VALUES (?, ?, 'claude', 'dev-auth', '/work', 1, ?, ?)",
            (tid, sid, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_session_runs "
            "(id, thread_id, provider, host_id, cwd, launch_origin, started_at) "
            "VALUES (?, ?, 'claude', 'dev-auth', '/work', 'managed', ?)",
            (rid, tid, now_str),
        )
        conn.commit()

    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [
            str(rust_bin),
            "--bind",
            f"127.0.0.1:{port}",
            "--database",
            str(live_db),
            "--search-database",
            str(search_db),
            "--objects-root",
            str(objects_root),
            "--jwt-secret",
            "test-jwt-secret-32-bytes-minimum!!",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        deadline = time.monotonic() + 10.0
        with httpx.Client(base_url=base_url, timeout=2.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    err = proc.stderr.read() if proc.stderr else ""
                    raise RuntimeError(f"longhouse-server exited early: {err}")
                try:
                    if client.get("/api/readyz").status_code == 200:
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.02)

            ev = {
                "events": [
                    {
                        "runtime_key": f"claude:{sid}",
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-auth",
                        "source": "claude_hook",
                        "kind": "phase_signal",
                        "phase": "running",
                        "tool_name": "Bash",
                        "occurred_at": (now + timedelta(seconds=5)).isoformat().replace("+00:00", "Z"),
                        "dedupe_key": "dk-auth-1",
                        "payload": {},
                    }
                ]
            }
            assert client.post("/api/agents/runtime/events/batch", json=ev).status_code == 401
            assert (
                client.post(
                    "/api/agents/runtime/events/batch",
                    json=ev,
                    headers={"X-Agents-Token": "zdt_wrong_token"},
                ).status_code
                == 401
            )
            ok1 = client.post(
                "/api/agents/runtime/events/batch",
                json=ev,
                headers={"X-Agents-Token": raw_token},
            )
            assert ok1.status_code == 200
            assert ok1.json()["accepted"] == 1
            ok2 = client.get(
                f"/api/agents/sessions/{sid}/subagents",
                headers={"X-Agents-Token": raw_token},
            )
            assert ok2.status_code == 200

            ws = client.get(
                "/api/agents/machines/dev-auth/workspaces",
                headers={"X-Agents-Token": raw_token},
            )
            assert ws.status_code == 200
            assert ws.json()["device_id"] == "dev-auth"
            assert isinstance(ws.json()["workspaces"], list)

            manifest = client.get(
                "/api/agents/sessions/archive-manifest?include_test=true",
                headers={"X-Agents-Token": raw_token},
            )
            assert manifest.status_code == 200
            mbody = manifest.json()
            assert mbody["total"] >= 1
            assert any(s["id"] == sid for s in mbody["sessions"])

            ti = client.get(
                f"/api/agents/sessions/{sid}/turn-index",
                headers={"X-Agents-Token": raw_token},
            )
            assert ti.status_code == 200
            assert ti.json()["total_turns"] == 0
            assert ti.json()["turns"] == []
            assert ti.json()["session_id"] == sid
            assert (
                client.get(
                    f"/api/agents/sessions/{uuid4()}/turn-index",
                    headers={"X-Agents-Token": raw_token},
                ).status_code
                == 404
            )
            assert (
                client.get(
                    f"/api/agents/sessions/{sid}/turn-index?branch_mode=bogus",
                    headers={"X-Agents-Token": raw_token},
                ).status_code
                == 400
            )
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)


def test_longhouse_runtime_phase3c_read_routes(tmp_path: Path):
    """Verify read routes (/filters, /sessions/summary, /workspaces, /turn-index)."""
    rust_bin = _runtime_bin()
    if not rust_bin.exists():
        pytest.skip(f"longhouse-server binary missing at {rust_bin}")

    live_db = tmp_path / "live_3c.db"
    search_db = tmp_path / "search_3c.db"
    objects_root = tmp_path / "objects-v2"
    objects_root.mkdir()

    _init_catalog_db(live_db)
    now = datetime.now(UTC).replace(microsecond=0)
    now_str = now.strftime("%Y-%m-%d %H:%M:%S.000000")
    sid, tid = str(uuid4()), str(uuid4())
    gen_id = str(uuid4())
    first_order_key = [1_700_000_000_000_000, "cinder", "claude", "src-a", "u1", 1, 0]
    user_turns = [
        {
            "order_key": [1_700_000_000_000_000, "cinder", "claude", "src-a", "u1", 1, 0],
            "event_id": "u1",
            "parent_uuid": "root",
            "turn": True,
            "preview": "first draft",
        },
        {
            "order_key": [1_700_000_001_000_000, "cinder", "claude", "src-a", "u2", 2, 0],
            "event_id": "u2",
            "parent_uuid": "root",
            "turn": True,
            "preview": "rewound prompt",
        },
        {
            "order_key": [1_700_000_001_500_000, "cinder", "claude", "src-a", "u2-text-1", 3, 0],
            "event_id": "u2-text-1",
            "parent_uuid": "u2",
            "turn": True,
            "preview": "extra detail",
        },
    ]

    with sqlite3.connect(live_db) as conn:
        conn.execute(
            "INSERT INTO sessions "
            "(session_id, tenant_id, owner_id, provider, environment, machine_id, cwd, project, "
            "user_messages, current_render_generation, started_at, last_activity_at, commit_seq, created_at, updated_at) "
            "VALUES (?, 'default', '1', 'claude', 'production', 'cinder', '/work/alpha', 'alpha', 2, ?, ?, ?, 1, ?, ?)",
            (sid, gen_id, now_str, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_session_catalog "
            "(session_id, provider, environment, project, device_id, cwd, primary_thread_id, origin_kind, "
            "user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) "
            "VALUES (?, 'claude', 'production', 'alpha', 'cinder', '/work/alpha', ?, 'managed', 2, ?, ?, ?, 0)",
            (sid, tid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_timeline_cards "
            "(session_id, provider, environment, project, device_id, cwd, parser_revision, "
            "user_messages, started_at, last_activity_at, updated_at) "
            "VALUES (?, 'claude', 'production', 'alpha', 'cinder', '/work/alpha', 'v1', 2, ?, ?, ?)",
            (sid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO live_sessions "
            "(session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) "
            "VALUES (?, '1', 'claude', 'cinder', 'idle', ?, ?, ?)",
            (sid, now_str, now_str, now_str),
        )
        conn.execute(
            "INSERT INTO render_generations "
            "(generation_id, session_id, parser_revision, ordering_revision, state, source_chain_hash, "
            "object_count, event_count, first_order_key, commit_seq, created_at, updated_at) "
            "VALUES (?, ?, 'p1', 'o1', 'active', 'chainhash', 1, 3, ?, 1, ?, ?)",
            (gen_id, sid, json.dumps(first_order_key), now_str, now_str),
        )
        conn.execute(
            "INSERT INTO render_objects "
            "(object_id, generation_id, session_id, source_envelope_id, object_hash, payload_hash, "
            "object_path, uncompressed_size, compressed_size, event_count, user_messages, "
            "semantic_projection_version, user_turns, first_order_key, last_order_key, first_order_time_us, first_machine_id, "
            "first_provider, first_opaque_source_id, first_source_position, first_event_subordinal, "
            "commit_seq, created_at) "
            "VALUES (?, ?, ?, 'env0', 'hash0', 'phash0', 'obj/0', 256, 128, 3, 2, "
            "4, ?, ?, ?, 1700000000000000, 'cinder', 'claude', 'src-a', 1, 0, 1, ?)",
            (str(uuid4()), gen_id, sid, json.dumps(user_turns), json.dumps(first_order_key), json.dumps(first_order_key), now_str),
        )
        conn.commit()

    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [
            str(rust_bin),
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
        deadline = time.monotonic() + 10.0
        with httpx.Client(base_url=base_url, timeout=2.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    err = proc.stderr.read() if proc.stderr else ""
                    raise RuntimeError(f"longhouse-server exited early: {err}")
                try:
                    if client.get("/api/readyz").status_code == 200:
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.02)

            f = client.get("/api/timeline/filters")
            assert f.status_code == 200
            assert f.headers.get("cache-control") == "private, max-age=60"
            assert f.json() == {"projects": ["alpha"], "providers": ["claude"], "machines": ["cinder"]}

            s = client.get("/api/timeline/sessions/summary")
            assert s.status_code == 200
            assert s.headers.get("x-limit-cap") == "100"
            sbody = s.json()
            assert sbody["total"] == 1
            assert sbody["sessions"][0]["id"] == sid
            assert sbody["sessions"][0]["project"] == "alpha"
            assert sbody["sessions"][0]["turn_count"] == 2

            w = client.get("/api/timeline/machines/cinder/workspaces")
            assert w.status_code == 200
            assert w.json()["device_id"] == "cinder"

            ti_head = client.get(f"/api/timeline/sessions/{sid}/turn-index?branch_mode=head")
            assert ti_head.status_code == 200
            head_body = ti_head.json()
            assert head_body["generation_id"] == gen_id
            assert head_body["objects_indexed"] == 1
            assert head_body["objects_decoded"] == 0
            assert head_body["total_turns"] == 1
            assert head_body["turns"][0]["preview"] == "rewound prompt\n\nextra detail"

            ti_all = client.get(f"/api/timeline/sessions/{sid}/turn-index?branch_mode=all")
            assert ti_all.status_code == 200
            all_body = ti_all.json()
            assert all_body["total_turns"] == 2
            assert [t["preview"] for t in all_body["turns"]] == ["first draft", "rewound prompt\n\nextra detail"]
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)


def test_longhouse_runtime_phase3d_worklog_recall_presence_health_sse_control_ws(tmp_path: Path):
    """Verify worklog, recall/context, storage-v2, presence, health, SSE stream, and control WS in-process."""
    rust_bin = _runtime_bin()
    searchd_bin = _searchd_bin()
    if not rust_bin.exists():
        pytest.skip(f"longhouse-server binary missing at {rust_bin}")
    if not searchd_bin.exists():
        pytest.skip(f"longhouse-searchd binary missing at {searchd_bin}")

    live_db = tmp_path / "live_3d.db"
    search_db = tmp_path / "search_3d.db"
    objects_root = tmp_path / "objects-v2"
    objects_root.mkdir()

    _init_catalog_db(live_db)
    now = datetime(2026, 6, 15, 16, 0, 0, tzinfo=UTC)
    now_str = now.strftime("%Y-%m-%d %H:%M:%S.000000")
    sid = str(uuid4())
    gid = str(uuid4())
    with sqlite3.connect(live_db) as conn:
        conn.execute(
            "INSERT INTO sessions "
            "(session_id, tenant_id, owner_id, provider, environment, machine_id, cwd, project, "
            "user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) "
            "VALUES (?, 'default', '1', 'claude', 'production', 'cinder', '/work/demo', 'demo', 1, ?, ?, 5, ?, ?)",
            (sid, now_str, now_str, now_str, now_str),
        )
        conn.commit()

    ts_us = int(now.timestamp() * 1_000_000)
    obj_id = hashlib.sha256(b"phase3d-obj-1").hexdigest()
    source_epoch = str(uuid4())

    async def _seed_search_db() -> None:
        seed_sock_dir = Path("/tmp") / f"lhsd-3d-{uuid4().hex[:10]}"
        seed_sock_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        seed_sock = seed_sock_dir / "searchd.sock"
        sd_proc = await asyncio.create_subprocess_exec(
            str(searchd_bin),
            "--database",
            str(search_db),
            "--socket",
            str(seed_sock),
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        try:
            deadline = asyncio.get_running_loop().time() + 10.0
            while True:
                try:
                    await _lhr2_call(seed_sock, "search.ping.v2", timeout=1.0)
                    break
                except Exception:
                    if asyncio.get_running_loop().time() >= deadline:
                        raise
                    await asyncio.sleep(0.03)

            await _lhr2_call(
                seed_sock,
                "search.index.object.v2",
                {
                    "session_id": sid,
                    "generation_id": gid,
                    "object_id": obj_id,
                    "desired_revision": 5,
                    "provider": "claude",
                    "machine_id": "cinder",
                    "project": "demo",
                    "environment": "production",
                    "cwd": "/work/demo",
                    "git_repo": "github.com/cipher982/longhouse",
                    "opaque_source_id": "src-3d",
                    "source_epoch": source_epoch,
                    "records": [
                        {
                            "event_id": "ev-u1",
                            "record_ordinal": 0,
                            "order_time_us": ts_us,
                            "source_position": 0,
                            "event_subordinal": 0,
                            "role": "user",
                            "interaction_kind": None,
                            "content_text": "Investigate why catalogd WAL checkpoint stalled",
                            "tool_name": None,
                            "tool_input_text": None,
                            "tool_output_text": None,
                            "tool_call_id": None,
                            "thread_id": None,
                            "branch_kind": "primary",
                        },
                        {
                            "event_id": "ev-a1",
                            "record_ordinal": 1,
                            "order_time_us": ts_us + 1_000_000,
                            "source_position": 100,
                            "event_subordinal": 0,
                            "role": "assistant",
                            "interaction_kind": None,
                            "content_text": "Found a long-running reader snapshot holding the WAL frame.",
                            "tool_name": None,
                            "tool_input_text": None,
                            "tool_output_text": None,
                            "tool_call_id": None,
                            "thread_id": None,
                            "branch_kind": "primary",
                        },
                    ],
                },
            )
            await _lhr2_call(
                seed_sock,
                "search.index.publish.v2",
                {
                    "session_id": sid,
                    "generation_id": gid,
                    "owner_id": "1",
                    "desired_revision": 5,
                    "object_count": 1,
                    "object_set_hash": _object_set_hash([obj_id]),
                    "event_count": 2,
                    "device_id": "cinder",
                    "project": "demo",
                    "provider": "claude",
                    "environment": "production",
                    "cwd": "/work/demo",
                    "git_repo": "github.com/cipher982/longhouse",
                    "started_at": now.isoformat(),
                    "hidden_from_default_timeline": False,
                    "origin_kind": None,
                },
            )
        finally:
            sd_proc.terminate()
            try:
                await asyncio.wait_for(sd_proc.wait(), timeout=5.0)
            except TimeoutError:
                sd_proc.kill()
                await sd_proc.wait()
            shutil.rmtree(seed_sock_dir, ignore_errors=True)

    asyncio.run(_seed_search_db())

    port = _free_port()
    base_url = f"http://127.0.0.1:{port}"
    proc = subprocess.Popen(
        [
            str(rust_bin),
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
        deadline = time.monotonic() + 10.0
        with httpx.Client(base_url=base_url, timeout=2.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    err = proc.stderr.read() if proc.stderr else ""
                    raise RuntimeError(f"longhouse-server exited early: {err}")
                try:
                    if client.get("/api/readyz").status_code == 200:
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.02)

            # 1. /api/agents/worklog/day
            wl = client.get("/api/agents/worklog/day?date=2026-06-15&timezone=America/New_York&include_test=1")
            assert wl.status_code == 200, wl.text
            wl_json = wl.json()
            assert wl_json["date"] == "2026-06-15"
            assert wl_json["timezone"] == "America/New_York"
            assert wl_json["source"] == "longhouse-worklog-search-v2"
            assert wl_json["stats"]["session_count"] == 1
            assert wl_json["stats"]["message_count"] == 2
            assert wl_json["stats"]["event_count"] == 2
            assert wl_json["sessions"][0]["id"] == sid
            assert wl_json["sessions"][0]["event_count"] == 2
            assert wl_json["sessions"][0]["message_count"] == 2
            assert isinstance(wl_json["projection_lag"], bool)
            assert wl_json["events"][0]["timestamp"].endswith("Z")
            assert wl_json["sessions"][0]["first_event_at"].endswith("Z")
            assert wl_json["sessions"][0]["last_event_at"].endswith("Z")
            assert wl_json["sessions"][0]["first_message_at"].endswith("Z")
            assert wl_json["sessions"][0]["started_at"].endswith("Z")

            dst_wl = client.get("/api/agents/worklog/day?date=2024-09-08&timezone=America/Santiago")
            assert dst_wl.status_code == 200, dst_wl.text

            assert client.get("/api/agents/worklog/day?date=2026-06-15&timezone=Not/A_Zone").status_code == 400
            assert client.get("/api/agents/worklog/day?date=not-a-date").status_code == 422
            assert client.get("/api/agents/worklog/day?date=2026-6-5").status_code == 422

            # 2. /api/agents/recall/context with rr1_ ref
            payload = bytes([1]) + UUID(sid).bytes + UUID(gid).bytes + ts_us.to_bytes(8, "big")
            rr1_ref = "rr1_" + base64.urlsafe_b64encode(payload).decode("ascii").rstrip("=")

            bad_q = client.get(f"/api/agents/recall/context?ref={rr1_ref}&bogus=1")
            assert bad_q.status_code == 422
            assert bad_q.json()["detail"]["code"] == "unknown_query_parameters"

            bad_ref = client.get("/api/agents/recall/context?ref=bad_token")
            assert bad_ref.status_code == 422
            assert bad_ref.json()["detail"]["code"] == "invalid_recall_ref"

            ctx = client.get(f"/api/agents/recall/context?ref={rr1_ref}&before=1&after=1")
            assert ctx.status_code == 200, ctx.text
            cbody = ctx.json()
            assert cbody["ref"] == rr1_ref
            assert cbody["session_id"] == sid
            assert cbody["total_events"] == 2

            # 3. Storage-v2 capabilities, source resume, source-epoch manifest, machine-presence & sleeps
            caps = client.get("/api/agents/storage/v2/capabilities?machine_id=cinder")
            assert caps.status_code == 200, caps.text
            cjson = caps.json()
            assert cjson["protocol_version"] == 2
            assert cjson["cutover"] is True
            assert cjson["machine_id"] == "cinder"
            assert cjson["ingest_path"] == "/api/agents/storage/v2/envelopes"
            assert cjson["max_source_resume_sources"] == 64

            res = client.post(
                "/api/agents/storage/v2/sources/resume",
                headers={"X-Longhouse-Machine-Id": "cinder"},
                json={"sources": [{"provider": "claude", "opaque_source_id": "/tmp/s1.jsonl", "range_kind": "byte_offset"}]},
            )
            assert res.status_code == 200, res.text
            rjson = res.json()
            assert rjson["v"] == 1
            assert len(rjson["sources"]) == 1
            assert (
                client.post(
                    "/api/agents/storage/v2/sources/resume",
                    headers={"X-Longhouse-Machine-Id": "cinder"},
                    json={"sources": [], "extra_bad": 1},
                ).status_code
                == 422
            )

            mf_miss = client.get(
                f"/api/agents/storage/v2/source-epochs/{uuid4()}/manifest",
                headers={"X-Longhouse-Machine-Id": "cinder"},
            )
            assert mf_miss.status_code == 404
            assert mf_miss.json()["detail"]["code"] == "source_epoch_not_found"
            assert (
                client.get(
                    "/api/agents/storage/v2/source-epochs/not-a-uuid/manifest",
                    headers={"X-Longhouse-Machine-Id": "cinder"},
                ).status_code
                == 422
            )

            pol = client.get("/api/agents/machine-presence/policy")
            assert pol.status_code == 200, pol.text
            assert pol.json()["enabled"] is False
            assert pol.json()["min_interval_seconds"] == 60

            upd = client.post(
                "/api/agents/machine-presence",
                headers={"X-Longhouse-Machine-Id": "cinder"},
                json={"state": "active", "source": "macos_iokit", "idle_seconds": 360},
            )
            assert upd.status_code == 403, upd.text

            slp = client.post(
                "/api/agents/machine-sleeps",
                headers={"X-Longhouse-Machine-Id": "cinder"},
                json={"sleeps": [{"slept_at": "2026-06-15T10:00:00Z", "woke_at": "2026-06-15T11:00:00Z"}]},
            )
            assert slp.status_code == 200, slp.text
            assert slp.json()["recorded"] == 1

            # 4. Health probes + timeline + SSE
            assert client.get("/api/livez").json() == {"status": "ok"}
            assert client.get("/api/readyz").status_code == 200
            h_resp = client.get("/api/health")
            assert h_resp.status_code == 200, h_resp.text
            h = h_resp.json()
            assert h["status"] == "healthy"
            assert h["runtime"]["admission"] == "open"
            assert isinstance(h["runtime"]["epoch"], str) and len(h["runtime"]["epoch"]) == 32
            assert h["checks"]["control_channel"]["connected_machines"] == 0
            assert "version" in h["build"]

            assert client.get("/api/health/served").json()["status"] == "pass"
            assert client.get("/api/health/db").json()["status"] == "ready"

            tl = client.get("/api/timeline/sessions")
            assert tl.status_code == 200
            assert tl.headers.get("x-limit-cap") == "100"

            with client.stream("GET", "/api/agents/sessions/stream?limit=10") as sse_resp:
                assert sse_resp.status_code == 200
                assert sse_resp.headers.get("x-limit-cap") == "100"
                events_seen: list[str] = []
                connected_data = None
                for line in sse_resp.iter_lines():
                    if line.startswith("event:"):
                        events_seen.append(line.split(":", 1)[1].strip())
                    elif line.startswith("data:") and connected_data is None and events_seen == ["connected"]:
                        connected_data = line.split(":", 1)[1].strip()
                    if len(events_seen) >= 2:
                        break
                assert events_seen[:2] == ["connected", "host_lifecycle"]
                assert connected_data is not None and '"source":"runtime_host"' in connected_data

            # 5. Control WS: reject Origin, then hello/heartbeat/ping/yield
            async def _exercise_control_ws() -> None:
                ws_url = f"ws://127.0.0.1:{port}/api/agents/control/ws"
                try:
                    async with websockets.connect(ws_url, origin="https://evil.example"):
                        raise AssertionError("expected Origin rejection")
                except Exception:
                    pass

                async with websockets.connect(ws_url) as sock:
                    await sock.send(json.dumps({"type": "hello", "device_id": "cinder", "machine_name": "cinder"}))
                    f1 = json.loads(await asyncio.wait_for(sock.recv(), timeout=3.0))
                    f2 = json.loads(await asyncio.wait_for(sock.recv(), timeout=3.0))
                    assert f1["type"] == "host.lifecycle"
                    assert f1["state"] == "serving"
                    assert f1["admission"] == "open"
                    assert f2["type"] == "hello_ack" and f2["admission"] == "open"

                    assert client.get("/api/health").json()["checks"]["control_channel"]["connected_machines"] == 1

                    await sock.send(json.dumps({"type": "heartbeat", "ts": 100}))
                    hb = json.loads(await asyncio.wait_for(sock.recv(), timeout=3.0))
                    assert hb == {"type": "heartbeat_ack", "ts": 100}

                    await sock.send(json.dumps({"type": "ping", "ts": 42}))
                    pong = json.loads(await asyncio.wait_for(sock.recv(), timeout=3.0))
                    assert pong == {"type": "pong", "ts": 42}

                    async with websockets.connect(ws_url) as sock2:
                        await sock2.send(json.dumps({"type": "hello", "device_id": "cinder", "yield": True}))
                        try:
                            await asyncio.wait_for(sock2.recv(), timeout=3.0)
                        except websockets.exceptions.ConnectionClosed as exc:
                            assert exc.rcvd is not None and exc.rcvd.code == 4409

            asyncio.run(_exercise_control_ws())
            time.sleep(0.05)
            assert client.get("/api/health").json()["checks"]["control_channel"]["connected_machines"] == 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)


def test_rust_catalogd_sql_statements_compile_against_live_schema(tmp_path: Path):
    """Every static SQL statement in Rust longhouse-catalogd must reference real tables and columns."""
    db = tmp_path / "schema_audit.db"
    _init_catalog_db(db)

    src_dir = REPO_ROOT / "runtime-host" / "crates" / "longhouse-catalogd" / "src"
    str_re = re.compile(r'"((?:[^"\\]|\\.)*)"', re.S)
    checked = 0
    errors: list[tuple[str, int, str, str]] = []

    conn = sqlite3.connect(str(db))
    conn.executescript(_PACK_INDEX_SCHEMA)
    try:
        for rs in sorted(src_dir.glob("*.rs")):
            if rs.name == "schema.rs":
                continue
            prod_text = rs.read_text(encoding="utf-8").split("#[cfg(test)]")[0]
            for match in str_re.finditer(prod_text):
                raw = match.group(1)
                sql = re.sub(r"\\\n[ \t]*", "", raw).strip()
                sql = sql.replace('\\"', '"').replace("\\n", "\n")
                if not re.match(r"^(SELECT|INSERT|UPDATE|DELETE|WITH)\s", sql, re.I):
                    continue
                sql_test = re.sub(r"\{[a-zA-Z0-9_]*ph[a-zA-Z0-9_]*\}", "?", sql)
                sql_test = re.sub(r"\{placeholders\}", "?", sql_test)
                if "{" in sql_test or "}" in sql_test:
                    continue
                if not re.search(r"\b(FROM|INTO|SET)\b", sql_test, re.I):
                    continue
                checked += 1
                try:
                    conn.execute("EXPLAIN QUERY PLAN " + sql_test)
                except sqlite3.ProgrammingError:
                    pass
                except sqlite3.OperationalError as exc:
                    msg = str(exc)
                    if "no such table" in msg or "no such column" in msg or "has no column named" in msg:
                        line = prod_text[: match.start()].count("\n") + 1
                        errors.append((rs.name, line, msg, sql[:180]))
    finally:
        conn.close()

    assert checked >= 500, f"expected >=500 SQL statements audited, saw {checked}"
    assert errors == [], f"Rust catalogd SQL schema mismatches: {errors}"


@pytest.mark.asyncio
async def test_rust_reader_fences_and_exits_3_even_with_parked_unread_socket():
    rust_bin = _catalogd_bin()
    if not rust_bin.exists():
        pytest.skip(f"longhouse-catalogd binary missing at {rust_bin}")

    root = Path("/tmp") / f"lhrc-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    database = root / "live.db"
    _init_catalog_db(database)
    writer_sock = root / "catalogd.sock"
    reader_sock = root / "reader.sock"
    writer_proc = await asyncio.create_subprocess_exec(
        str(rust_bin),
        "--writer",
        "--database",
        str(database),
        "--socket",
        str(writer_sock),
        "--runtime-boot-id",
        "fence-test",
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    reader_proc: asyncio.subprocess.Process | None = None
    parked = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        deadline = asyncio.get_running_loop().time() + 10.0
        while True:
            try:
                await _lhr2_call(writer_sock, "ping.v2", timeout=1.0)
                break
            except Exception:
                if asyncio.get_running_loop().time() >= deadline:
                    raise
                await asyncio.sleep(0.03)

        reader_proc = await asyncio.create_subprocess_exec(
            str(rust_bin),
            "--reader",
            "--database",
            str(database),
            "--socket",
            str(reader_sock),
            "--runtime-boot-id",
            "fence-test",
            "--fence-poll-seconds",
            "0.2",
        )
        deadline = asyncio.get_running_loop().time() + 5.0
        while True:
            try:
                await _lhr2_call(reader_sock, "ping.v2", timeout=1.0)
                break
            except Exception:
                if asyncio.get_running_loop().time() >= deadline:
                    raise
                await asyncio.sleep(0.02)

        parked.connect(str(reader_sock))
        parked.setblocking(False)
        frame = _encode_lhr2_request("ping.v2", {})
        blob = frame * (200_000 // len(frame) + 1)
        try:
            parked.sendall(blob)
        except BlockingIOError:
            pass

        conn = sqlite3.connect(database)
        conn.execute("UPDATE catalog_meta SET catalog_id = ? WHERE singleton = 1", (str(uuid4()),))
        conn.commit()
        conn.close()

        exit_code = await asyncio.wait_for(reader_proc.wait(), timeout=5.0)
        assert exit_code == 3
    finally:
        parked.close()
        if reader_proc is not None and reader_proc.returncode is None:
            reader_proc.kill()
            await reader_proc.wait()
        if writer_proc.returncode is None:
            writer_proc.terminate()
            try:
                await asyncio.wait_for(writer_proc.wait(), timeout=5.0)
            except TimeoutError:
                writer_proc.kill()
                await writer_proc.wait()
        shutil.rmtree(root, ignore_errors=True)


def test_rust_server_boots_from_brand_new_empty_db_without_python_schema(tmp_path: Path):
    """Pure-Rust `longhouse-server serve --database <new>` initializes the v5 catalog schema natively."""
    server_bin = _server_bin()
    if not server_bin.exists():
        pytest.skip(f"longhouse-server binary missing at {server_bin}")

    live_db = tmp_path / "fresh-rust-only.db"
    assert not live_db.exists()
    port = _free_port()
    proc = subprocess.Popen(
        [
            str(server_bin),
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--database",
            str(live_db),
            "--auth-disabled",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        base = f"http://127.0.0.1:{port}"
        deadline = time.monotonic() + 10.0
        ready = False
        with httpx.Client(base_url=base, timeout=5.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    out, err = proc.communicate(timeout=2.0)
                    raise AssertionError(f"longhouse-server exited early ({proc.returncode}): stdout={out}\nstderr={err}")
                try:
                    r = client.get("/api/readyz")
                    if r.status_code == 200:
                        ready = True
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.05)

            assert ready, "longhouse-server never became ready on brand-new empty DB"
            assert live_db.exists()
            assert client.get("/api/livez").json() == {"status": "ok"}
            h = client.get("/api/health").json()
            assert h["status"] == "healthy"
            assert h["checks"]["catalogd"]["status"] == "pass"
            assert h["checks"]["catalogd"]["schema_version"] == 5
            assert client.get("/api/health/db").json()["status"] == "ready"
            assert client.get("/api/health/served").json()["status"] == "pass"
            tl = client.get("/api/timeline/sessions")
            assert tl.status_code == 200
            assert tl.json()["sessions"] == []
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)


def test_new_session_defaults_come_from_the_sessions_people_started(tmp_path: Path):
    """The launch presets web and iOS render, from real launches: the usual machine, the agent and model last started."""
    server_bin = _server_bin()
    if not server_bin.exists():
        pytest.skip(f"longhouse-server binary missing at {server_bin}")
    live_db = tmp_path / "defaults.db"
    _init_catalog_db(live_db)
    machines = ("build-box", "workbench")
    with sqlite3.connect(live_db) as conn:
        for name in machines:
            conn.execute(
                "INSERT INTO device_tokens (id, owner_id, device_id, token_hash) VALUES (?, 1, ?, ?)",
                (str(uuid4()), name, f"hash-{name}"),
            )
            # A machine that has reported stays in the directory while offline.
            conn.execute(
                "INSERT INTO live_heartbeat_stamps (device_id, received_at) VALUES (?, ?)",
                (name, "2026-12-01T00:00:00Z"),
            )
    port = _free_port()
    log = (tmp_path / "server.log").open("w+")
    proc = subprocess.Popen(
        [str(server_bin), "serve", "--host", "127.0.0.1", "--port", str(port), "--database", str(live_db), "--auth-disabled"],
        stdout=log,
        stderr=log,
    )

    codex_models = {
        "default": {"model": "gpt-5.6-luna"},
        "models": [{"model": "gpt-6.3-astra", "tier": "primary"}, {"model": "gpt-5.6-luna", "tier": "legacy"}],
    }

    async def _scenario(client: httpx.AsyncClient) -> None:
        async def directory() -> dict[str, dict[str, Any]]:
            res = await client.get("/api/timeline/machines")
            assert res.status_code == 200, res.text
            return {m["device_id"]: m["launch"] for m in res.json()["machines"]}

        async def start(device_id: str, provider: str, **config: str) -> None:
            body = {"device_id": device_id, "provider": provider, "cwd": "/work/demo", **config}
            res = await client.post("/api/sessions/console", json=body)
            assert res.status_code == 201, res.text

        sockets = []
        for name in machines:
            sock = await websockets.connect(f"ws://127.0.0.1:{port}/api/agents/control/ws")
            sockets.append(sock)
            await sock.send(
                json.dumps(
                    {
                        "type": "hello",
                        "device_id": name,
                        "machine_name": name,
                        "supports": ["claude.turn_start", "codex.turn_start"],
                        "provider_models": {"codex": codex_models},
                    }
                )
            )
            while json.loads(await asyncio.wait_for(sock.recv(), timeout=3.0))["type"] != "hello_ack":
                pass
        try:
            # Nobody has started anything: first by name, Codex, and the CLI's own model.
            before = await directory()
            assert [name for name, launch in before.items() if launch["is_default"]] == ["build-box"]
            assert before["workbench"]["default_provider"] == "codex"

            await start("workbench", "codex", model="gpt-6.3-astra", effort="high")
            await start("workbench", "codex", model="gpt-6.3-astra", effort="high")
            await start("build-box", "claude")

            # The newest launch names the agent; the habit names the machine.
            after = await directory()
            assert [name for name, launch in after.items() if launch["is_default"]] == ["workbench"]
            assert {launch["default_provider"] for launch in after.values()} == {"claude"}

            # Codex never ran on build-box, whose config still names an old model.
            res = await client.get("/api/timeline/machines/build-box/models")
            assert res.status_code == 200, res.text
            codex = next(p for p in res.json()["providers"] if p["provider"] == "codex")
            assert (codex["recommended_model"], codex["recommended_effort"]) == ("gpt-6.3-astra", "high")
            assert codex["default"]["model"] == "gpt-5.6-luna"

            # The usual machine drops off: the other one stands in and names it.
            await sockets.pop().close()
            for _ in range(50):
                left = await directory()
                if left["build-box"]["is_default"]:
                    break
                await asyncio.sleep(0.05)
            assert left["build-box"]["instead_of"] == "workbench"

            # With no list of its own it shows only what ran on it, never build-box's list.
            res = await client.get("/api/timeline/machines/workbench/models")
            rows = [m for p in res.json()["providers"] for m in p["models"]]
            assert [m for m in rows if m["source"] == "machine"] == []
        finally:
            for sock in sockets:
                await sock.close()

    async def _run() -> None:
        async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{port}", timeout=5.0) as client:
            deadline = time.monotonic() + 10.0
            while True:
                try:
                    if (await client.get("/api/readyz")).status_code == 200:
                        break
                except httpx.HTTPError:
                    pass
                assert proc.poll() is None and time.monotonic() < deadline, (tmp_path / "server.log").read_text()
                await asyncio.sleep(0.05)
            await _scenario(client)

    try:
        asyncio.run(_run())
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)
        log.close()


def test_app_installs_are_the_builds_the_phones_reported(tmp_path: Path):
    """`make ios-status` calls a build Running only from this route, so it must repeat the phone and nothing else."""
    server_bin = _server_bin()
    if not server_bin.exists():
        pytest.skip(f"longhouse-server binary missing at {server_bin}")
    live_db = tmp_path / "installs.db"
    _init_catalog_db(live_db)
    port = _free_port()
    log = (tmp_path / "server.log").open("w+")
    proc = subprocess.Popen(
        [str(server_bin), "serve", "--host", "127.0.0.1", "--port", str(port), "--database", str(live_db), "--auth-disabled"],
        stdout=log,
        stderr=log,
    )
    try:
        with httpx.Client(base_url=f"http://127.0.0.1:{port}", timeout=5.0) as client:
            deadline = time.monotonic() + 10.0
            while True:
                try:
                    if client.get("/api/readyz").status_code == 200:
                        break
                except httpx.HTTPError:
                    pass
                assert proc.poll() is None and time.monotonic() < deadline, (tmp_path / "server.log").read_text()
                time.sleep(0.05)

            assert client.get("/api/agents/app-installs").json() == {"installs": []}

            def register(token: str, environment: str, build: str, platform: str = "ios") -> None:
                body = {"device_token": token, "platform": platform, "push_environment": environment, "app_build_id": build}
                res = client.post("/api/devices/apns-register", json=body)
                assert res.status_code == 200, res.text

            register("a1" * 32, "sandbox", "0.1.117-dev+9e4dd3fa")
            register("b2" * 32, "production", "0.1.117 (9e4dd3fa)")
            register("c3" * 32, "production", "0.1.117 (9e4dd3fa)", platform="ios_widget")
            # An update registers again under the same push token.
            register("b2" * 32, "production", "0.1.118 (1f6d5c51)")

            res = client.get("/api/agents/app-installs")
            assert res.status_code == 200, res.text
            assert [(row["delivery"], row["app_build_id"]) for row in res.json()["installs"]] == [
                ("testflight", "0.1.118 (1f6d5c51)"),
                ("direct", "0.1.117-dev+9e4dd3fa"),
            ]
            assert all(row["last_seen_at"] for row in res.json()["installs"])
            assert "b2b2b2" not in res.text
    finally:
        proc.terminate()
        proc.wait(timeout=10)
        log.close()
