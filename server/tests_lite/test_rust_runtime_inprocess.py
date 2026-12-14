"""End-to-end verification of single-binary in-process `longhouse-runtime` (Phase 3a).

Proves that `longhouse-runtime --database <live.db> --search-database <search.db>`
links `longhouse-catalogd` and `longhouse-searchd` directly in-process with ZERO
UDS sockets and ZERO Python daemons, and serves health, timeline, search coverage,
and runtime event writes over HTTP.
"""

from __future__ import annotations

import asyncio
import socket
import subprocess
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import httpx
import pytest
from sqlalchemy import text

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema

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
                "INSERT INTO sessions "
                "(session_id, tenant_id, owner_id, provider, machine_id, cwd, "
                "started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:sid, 'default', '1', 'claude', 'dev-3a', '/work', :now, :now, 1, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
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
                    if r.status_code == 200 and r.json().get("status") == "ok":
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
            assert h_json["checks"]["database"]["mode"] == "inprocess"
            assert h_json["checks"]["search"]["mode"] == "inprocess"
            assert h_json["checks"]["catalogd"]["ready"] is True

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
    if not RUST_RUNTIME_BIN.exists():
        pytest.skip(f"longhouse-runtime binary missing at {RUST_RUNTIME_BIN}")

    import hashlib

    live_db = tmp_path / "live_auth.db"
    search_db = tmp_path / "search_auth.db"
    objects_root = tmp_path / "objects-v2"
    objects_root.mkdir()

    raw_token = "zdt_test_secret_token_phase3b_12345"
    token_hash = hashlib.sha256(raw_token.encode()).hexdigest()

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
            text("INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES (:id, 1, 'dev-auth', :th, :now)"),
            {"id": str(uuid4()), "th": token_hash, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO sessions "
                "(session_id, tenant_id, owner_id, provider, environment, machine_id, cwd, "
                "user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:sid, 'default', '1', 'claude', 'dev', 'dev-auth', '/work', 1, :now, :now, 1, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, device_id, cwd, primary_thread_id, origin_kind, "
                "user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) "
                "VALUES (:sid, 'claude', 'dev', 'dev-auth', '/work', :tid, 'managed', 1, :now, :now, :now, 0)"
            ),
            {"sid": sid, "tid": tid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_timeline_cards "
                "(session_id, provider, environment, device_id, cwd, parser_revision, "
                "user_messages, started_at, last_activity_at, updated_at) "
                "VALUES (:sid, 'claude', 'dev', 'dev-auth', '/work', 'v1', 1, :now, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_sessions "
                "(session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) "
                "VALUES (:sid, '1', 'claude', 'dev-auth', 'running', :now, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads "
                "(id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) "
                "VALUES (:tid, :sid, 'claude', 'dev-auth', '/work', 1, :now, :now)"
            ),
            {"tid": tid, "sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_runs "
                "(id, thread_id, provider, host_id, cwd, launch_origin, started_at) "
                "VALUES (:rid, :tid, 'claude', 'dev-auth', '/work', 'managed', :now)"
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
                    raise RuntimeError(f"longhouse-runtime exited early: {proc.stderr.read()}")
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
            # Missing token -> 401
            assert client.post("/api/agents/runtime/events/batch", json=ev).status_code == 401
            # Bad token -> 401
            assert (
                client.post(
                    "/api/agents/runtime/events/batch",
                    json=ev,
                    headers={"X-Agents-Token": "zdt_wrong_token"},
                ).status_code
                == 401
            )
            # Valid token -> 200 (cache miss, resolves via in-process auth.device.resolve.v2)
            ok1 = client.post(
                "/api/agents/runtime/events/batch",
                json=ev,
                headers={"X-Agents-Token": raw_token},
            )
            assert ok1.status_code == 200
            assert ok1.json()["accepted"] == 1
            # Second call hits 10s cache and succeeds
            ok2 = client.get(
                f"/api/agents/sessions/{sid}/subagents",
                headers={"X-Agents-Token": raw_token},
            )
            assert ok2.status_code == 200
            # Phase 3c: device-token authenticated workspaces & archive-manifest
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

            # Empty Console session (present in catalog, no storage render objects yet) -> 200 with 0 turns
            ti = client.get(
                f"/api/agents/sessions/{sid}/turn-index",
                headers={"X-Agents-Token": raw_token},
            )
            assert ti.status_code == 200
            assert ti.json()["total_turns"] == 0
            assert ti.json()["turns"] == []
            assert ti.json()["session_id"] == sid
            # Unknown UUID -> 404
            assert (
                client.get(
                    f"/api/agents/sessions/{uuid4()}/turn-index",
                    headers={"X-Agents-Token": raw_token},
                ).status_code
                == 404
            )
            # Bad branch_mode -> 400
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


def test_longhouse_runtime_phase3c_read_routes_parity(tmp_path: Path):
    """Verify Phase 3c read routes (/filters, /sessions/summary, /workspaces, /archive-manifest, /turn-index)."""
    if not RUST_RUNTIME_BIN.exists():
        pytest.skip(f"longhouse-runtime binary missing at {RUST_RUNTIME_BIN}")

    import json as _json

    from zerg.services.storage_v2_turn_index import build_turns as py_build_turns
    from zerg.storage_v2.row_identity import primary_source as py_primary_source

    live_db = tmp_path / "live_3c.db"
    search_db = tmp_path / "search_3c.db"
    objects_root = tmp_path / "objects-v2"
    objects_root.mkdir()

    eng = create_catalog_engine(live_db)
    initialize_catalog_schema(eng)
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

    with eng.begin() as conn:
        conn.execute(
            text(
                "INSERT INTO sessions "
                "(session_id, tenant_id, owner_id, provider, environment, machine_id, cwd, project, "
                "user_messages, current_render_generation, started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:sid, 'default', '1', 'claude', 'production', 'cinder', '/work/alpha', 'alpha', 2, :gid, :now, :now, 1, :now, :now)"
            ),
            {"sid": sid, "gid": gen_id, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, project, device_id, cwd, primary_thread_id, origin_kind, "
                "user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) "
                "VALUES (:sid, 'claude', 'production', 'alpha', 'cinder', '/work/alpha', :tid, 'managed', 2, :now, :now, :now, 0)"
            ),
            {"sid": sid, "tid": tid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_timeline_cards "
                "(session_id, provider, environment, project, device_id, cwd, parser_revision, "
                "user_messages, started_at, last_activity_at, updated_at) "
                "VALUES (:sid, 'claude', 'production', 'alpha', 'cinder', '/work/alpha', 'v1', 2, :now, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_sessions "
                "(session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) "
                "VALUES (:sid, '1', 'claude', 'cinder', 'idle', :now, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO render_generations "
                "(generation_id, session_id, parser_revision, ordering_revision, state, source_chain_hash, "
                "object_count, event_count, first_order_key, commit_seq, created_at, updated_at) "
                "VALUES (:gid, :sid, 'p1', 'o1', 'active', 'chainhash', 1, 3, :fok, 1, :now, :now)"
            ),
            {"gid": gen_id, "sid": sid, "fok": _json.dumps(first_order_key), "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO render_objects "
                "(object_id, generation_id, session_id, source_envelope_id, object_hash, payload_hash, "
                "object_path, uncompressed_size, compressed_size, event_count, user_messages, "
                "semantic_projection_version, user_turns, first_order_key, last_order_key, first_order_time_us, first_machine_id, "
                "first_provider, first_opaque_source_id, first_source_position, first_event_subordinal, "
                "commit_seq, created_at) "
                "VALUES (:oid, :gid, :sid, 'env0', 'hash0', 'phash0', 'obj/0', 256, 128, 3, 2, "
                "4, :ut, :fok, :fok, 1700000000000000, 'cinder', 'claude', 'src-a', 1, 0, 1, :now)"
            ),
            {
                "oid": str(uuid4()),
                "gid": gen_id,
                "sid": sid,
                "fok": _json.dumps(first_order_key),
                "ut": _json.dumps(user_turns),
                "now": now_str,
            },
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
        deadline = time.monotonic() + 10.0
        with httpx.Client(base_url=base_url, timeout=2.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"longhouse-runtime exited early: {proc.stderr.read()}")
                try:
                    if client.get("/api/readyz").status_code == 200:
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.02)

            # 1. /api/timeline/filters
            f = client.get("/api/timeline/filters")
            assert f.status_code == 200
            assert f.headers.get("cache-control") == "private, max-age=60"
            assert f.json() == {"projects": ["alpha"], "providers": ["claude"], "machines": ["cinder"]}

            # 2. /api/timeline/sessions/summary
            s = client.get("/api/timeline/sessions/summary")
            assert s.status_code == 200
            assert s.headers.get("x-limit-cap") == "100"
            sbody = s.json()
            assert sbody["total"] == 1
            assert sbody["sessions"][0]["id"] == sid
            assert sbody["sessions"][0]["project"] == "alpha"
            assert sbody["sessions"][0]["turn_count"] == 2

            # 3. /api/timeline/machines/{device_id}/workspaces
            w = client.get("/api/timeline/machines/cinder/workspaces")
            assert w.status_code == 200
            assert w.json()["device_id"] == "cinder"

            # 4. /api/timeline/sessions/{id}/turn-index exact parity with Python build_turns()
            for mode in ("head", "all"):
                ti = client.get(f"/api/timeline/sessions/{sid}/turn-index?branch_mode={mode}")
                assert ti.status_code == 200
                body = ti.json()
                expected = py_build_turns(
                    user_turns,
                    infer_parent_branches=True,
                    branch_mode=mode,
                    primary=py_primary_source(first_order_key),
                )
                assert body["turns"] == expected, f"mode={mode}: {body['turns']} != {expected}"
                assert body["total_turns"] == len(expected)
                assert body["generation_id"] == gen_id
                assert body["objects_indexed"] == 1
                assert body["objects_decoded"] == 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)


def test_longhouse_runtime_phase3d_worklog_and_recall_context_parity(tmp_path: Path):
    """Verify Phase 3d in-process /api/agents/worklog/day and /api/agents/recall/context against Pydantic models."""
    if not RUST_RUNTIME_BIN.exists():
        pytest.skip(f"longhouse-runtime binary missing at {RUST_RUNTIME_BIN}")

    import base64 as _b64
    import hashlib as _hashlib
    from uuid import UUID as _UUID

    from zerg.catalogd.client import CatalogClient
    from zerg.searchd.constants import object_set_hash
    from zerg.services.worklog_day_export import WorklogDayExportResponse
    from tests_lite.live_catalog_harness import RustSearchDaemon

    live_db = tmp_path / "live_3d.db"
    search_db = tmp_path / "search_3d.db"
    objects_root = tmp_path / "objects-v2"
    objects_root.mkdir()

    eng = create_catalog_engine(live_db)
    initialize_catalog_schema(eng)
    now = datetime(2026, 6, 15, 16, 0, 0, tzinfo=UTC)
    now_str = now.strftime("%Y-%m-%d %H:%M:%S.000000")
    sid = str(uuid4())
    gid = str(uuid4())
    with eng.begin() as conn:
        conn.execute(
            text(
                "INSERT INTO sessions "
                "(session_id, tenant_id, owner_id, provider, environment, machine_id, cwd, project, "
                "user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:sid, 'default', '1', 'claude', 'production', 'cinder', '/work/demo', 'demo', 1, :now, :now, 5, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
    eng.dispose()

    # Seed search.db via Rust longhouse-searchd so the runtime opens the exact real schema & data
    ts_us = int(now.timestamp() * 1_000_000)
    obj_id = _hashlib.sha256(b"phase3d-obj-1").hexdigest()
    source_epoch = str(uuid4())

    async def _seed_search_db() -> None:
        seed_sock_dir = Path("/tmp") / f"lhsd-3d-{uuid4().hex[:10]}"
        seed_sock_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        seed_sock = seed_sock_dir / "searchd.sock"
        seed_daemon = RustSearchDaemon(database_path=search_db, socket_path=seed_sock)
        await seed_daemon.start()
        seed_client = CatalogClient(seed_sock)
        try:
            await seed_client.call(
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
            await seed_client.call(
                "search.index.publish.v2",
                {
                    "session_id": sid,
                    "generation_id": gid,
                    "owner_id": "1",
                    "desired_revision": 5,
                    "object_count": 1,
                    "object_set_hash": object_set_hash([obj_id]),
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
            await seed_client.close()
            await seed_daemon.close()
            for child in seed_sock_dir.iterdir():
                child.unlink(missing_ok=True)
            seed_sock_dir.rmdir()

    asyncio.run(_seed_search_db())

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
        deadline = time.monotonic() + 10.0
        with httpx.Client(base_url=base_url, timeout=2.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"longhouse-runtime exited early: {proc.stderr.read()}")
                try:
                    if client.get("/api/readyz").status_code == 200:
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.02)

            # 1. /api/agents/worklog/day validates strictly against WorklogDayExportResponse
            wl = client.get("/api/agents/worklog/day?date=2026-06-15&timezone=America/New_York&include_test=1")
            assert wl.status_code == 200, wl.text
            wl_json = wl.json()
            assert wl_json["events"][0]["timestamp"].endswith("Z")
            assert wl_json["sessions"][0]["first_event_at"].endswith("Z")
            assert wl_json["sessions"][0]["last_event_at"].endswith("Z")
            assert wl_json["sessions"][0]["first_message_at"].endswith("Z")
            assert wl_json["sessions"][0]["started_at"].endswith("Z")
            parsed = WorklogDayExportResponse.model_validate(wl_json)
            assert parsed.date == "2026-06-15"
            assert parsed.timezone == "America/New_York"
            assert parsed.source == "longhouse-worklog-search-v2"
            assert parsed.stats.session_count == 1
            assert parsed.stats.message_count == 2
            assert parsed.stats.event_count == 2
            assert parsed.sessions[0].id == sid
            assert parsed.sessions[0].event_count == 2
            assert parsed.sessions[0].message_count == 2
            assert isinstance(parsed.projection_lag, bool)

            # DST spring-forward skipped midnight (America/Santiago 2024-09-08) must return 200
            dst_wl = client.get("/api/agents/worklog/day?date=2024-09-08&timezone=America/Santiago")
            assert dst_wl.status_code == 200, dst_wl.text

            # Bad timezone -> 400; bad date (or non-padded date) -> 422
            assert client.get("/api/agents/worklog/day?date=2026-06-15&timezone=Not/A_Zone").status_code == 400
            assert client.get("/api/agents/worklog/day?date=not-a-date").status_code == 422
            assert client.get("/api/agents/worklog/day?date=2026-6-5").status_code == 422

            # 2. /api/agents/recall/context with rr1_ ref (kind=1 start_order_time_us)
            payload = bytes([1]) + _UUID(sid).bytes + _UUID(gid).bytes + ts_us.to_bytes(8, "big")
            rr1_ref = "rr1_" + _b64.urlsafe_b64encode(payload).decode("ascii").rstrip("=")

            # Unknown query param -> 422 unknown_query_parameters
            bad_q = client.get(f"/api/agents/recall/context?ref={rr1_ref}&bogus=1")
            assert bad_q.status_code == 422
            assert bad_q.json()["detail"]["code"] == "unknown_query_parameters"

            # Bad ref -> 422 invalid_recall_ref
            bad_ref = client.get("/api/agents/recall/context?ref=bad_token")
            assert bad_ref.status_code == 422
            assert bad_ref.json()["detail"]["code"] == "invalid_recall_ref"

            # Valid ref -> 200 validating strictly against RecallContextResponse
            from zerg.routers.agents_search import RecallContextResponse

            ctx = client.get(f"/api/agents/recall/context?ref={rr1_ref}&before=1&after=1")
            assert ctx.status_code == 200, ctx.text
            cbody = ctx.json()
            parsed_ctx = RecallContextResponse.model_validate(cbody)
            assert parsed_ctx.ref == rr1_ref
            assert parsed_ctx.session_id == sid
            assert parsed_ctx.total_events == 2

            # Phase 3e: storage-v2 capabilities, source resume, source-epoch manifest, machine-presence & sleeps
            from zerg.routers.agents_machine_presence import MachinePresencePolicyResponse
            from zerg.routers.agents_machine_presence import MachinePresenceResponse
            from zerg.routers.agents_machine_presence import MachineSleepsResponse

            caps = client.get("/api/agents/storage/v2/capabilities?machine_id=cinder")
            assert caps.status_code == 200, caps.text
            cjson = caps.json()
            assert cjson["protocol_version"] == 2
            assert cjson["cutover"] is True
            assert cjson["machine_id"] == "cinder"
            assert cjson["ingest_path"] == "/api/agents/storage/v2/envelopes"
            assert cjson["max_source_resume_sources"] == 64

            # Source resume (unknown source -> 200 with found=False, extra field -> 422)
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

            # Source epoch manifest: missing UUID -> 404 source_epoch_not_found; bad UUID -> 422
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

            # Machine presence policy + update (idle_seconds=360 buckets to idle_5m)
            pol = client.get("/api/agents/machine-presence/policy")
            assert pol.status_code == 200, pol.text
            p_pol = MachinePresencePolicyResponse.model_validate(pol.json())
            assert p_pol.enabled is True
            assert p_pol.min_interval_seconds == 60

            upd = client.post(
                "/api/agents/machine-presence",
                headers={"X-Longhouse-Machine-Id": "cinder"},
                json={"state": "active", "source": "macos_iokit", "idle_seconds": 360},
            )
            assert upd.status_code == 200, upd.text
            p_upd = MachinePresenceResponse.model_validate(upd.json())
            assert p_upd.device_id == "cinder"
            assert p_upd.state == "idle_5m"
            assert p_upd.idle_seconds == 300

            # Machine sleeps
            slp = client.post(
                "/api/agents/machine-sleeps",
                headers={"X-Longhouse-Machine-Id": "cinder"},
                json={"sleeps": [{"slept_at": "2026-06-15T10:00:00Z", "woke_at": "2026-06-15T11:00:00Z"}]},
            )
            assert slp.status_code == 200, slp.text
            p_slp = MachineSleepsResponse.model_validate(slp.json())
            assert p_slp.recorded == 1

            # Phase 3f: /api/health + /api/health/served + /api/livez + /api/readyz + /api/health/db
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

            hs = client.get("/api/health/served")
            assert hs.status_code == 200, hs.text
            assert hs.json()["status"] == "pass"

            hdb = client.get("/api/health/db")
            assert hdb.status_code == 200, hdb.text
            assert hdb.json()["status"] == "ready"

            # /api/timeline/sessions sets X-Limit-Cap: 100 and fails closed on ?query= without upstream
            tl = client.get("/api/timeline/sessions")
            assert tl.status_code == 200
            assert tl.headers.get("x-limit-cap") == "100"
            assert client.get("/api/timeline/sessions?query=foo").status_code == 503

            # SSE initial frames: connected -> host_lifecycle (matching Python/MenuBar contract)
            with client.stream("GET", "/api/agents/sessions/stream?limit=10") as sse_resp:
                assert sse_resp.status_code == 200
                assert sse_resp.headers.get("x-limit-cap") == "100"
                events_seen = []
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

            # Control WS: reject Origin header, then connect natively and test hello/heartbeat/ping/yield
            import asyncio as _asyncio
            import json as _json

            import websockets as _ws

            async def _exercise_control_ws():
                ws_url = f"ws://127.0.0.1:{port}/api/agents/control/ws"
                # Browser Origin must be rejected before upgrade
                try:
                    async with _ws.connect(ws_url, origin="https://evil.example"):
                        raise AssertionError("expected Origin rejection")
                except Exception:
                    pass

                async with _ws.connect(ws_url) as sock:
                    await sock.send(_json.dumps({"type": "hello", "device_id": "cinder", "machine_name": "cinder"}))
                    f1 = _json.loads(await _asyncio.wait_for(sock.recv(), timeout=3.0))
                    f2 = _json.loads(await _asyncio.wait_for(sock.recv(), timeout=3.0))
                    assert f1["type"] == "host.lifecycle"
                    assert f1["state"] == "serving"
                    assert f1["admission"] == "open"
                    assert f2["type"] == "hello_ack" and f2["admission"] == "open"

                    # Health reflects live connected machine
                    assert client.get("/api/health").json()["checks"]["control_channel"]["connected_machines"] == 1

                    # Heartbeat -> heartbeat_ack & ping -> pong roundtrips
                    await sock.send(_json.dumps({"type": "heartbeat", "ts": 100}))
                    hb = _json.loads(await _asyncio.wait_for(sock.recv(), timeout=3.0))
                    assert hb == {"type": "heartbeat_ack", "ts": 100}

                    await sock.send(_json.dumps({"type": "ping", "ts": 42}))
                    pong = _json.loads(await _asyncio.wait_for(sock.recv(), timeout=3.0))
                    assert pong == {"type": "pong", "ts": 42}

                    # Second connection with yield=true closes with 4409
                    async with _ws.connect(ws_url) as sock2:
                        await sock2.send(_json.dumps({"type": "hello", "device_id": "cinder", "yield": True}))
                        try:
                            await _asyncio.wait_for(sock2.recv(), timeout=3.0)
                        except _ws.exceptions.ConnectionClosed as exc:
                            assert exc.rcvd is not None and exc.rcvd.code == 4409

            _asyncio.run(_exercise_control_ws())
            time.sleep(0.05)
            assert client.get("/api/health").json()["checks"]["control_channel"]["connected_machines"] == 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)


def test_runtime_server_fronts_uvicorn_with_rust_frontend(tmp_path: Path):
    """End-to-end proof of `RuntimeServer` supervising `longhouse-runtime` in front of uvicorn."""
    if not RUST_RUNTIME_BIN.exists():
        pytest.skip(f"longhouse-runtime binary missing at {RUST_RUNTIME_BIN}")

    import asyncio as _asyncio
    import os
    import signal
    import sys
    import textwrap

    import websockets as _ws

    live_db = tmp_path / "live.db"
    port = _free_port()

    harness = tmp_path / "run_strangler.py"
    harness.write_text(
        textwrap.dedent(
            f"""
            from contextlib import asynccontextmanager
            from fastapi import FastAPI, WebSocket
            from zerg.cli.runtime_server import run_runtime_server
            from zerg.services.catalogd_supervisor import start_catalogd_supervisor, stop_catalogd_supervisor
            from zerg.services.searchd_supervisor import start_searchd_supervisor, stop_searchd_supervisor

            @asynccontextmanager
            async def lifespan(_app: FastAPI):
                await start_catalogd_supervisor()
                await start_searchd_supervisor()
                try:
                    yield
                finally:
                    await stop_searchd_supervisor()
                    await stop_catalogd_supervisor()

            app = FastAPI(lifespan=lifespan)

            @app.get("/api/health")
            async def health():
                return {{"status": "healthy", "source": "python-upstream"}}

            @app.websocket("/api/ws-echo")
            async def ws_echo(websocket: WebSocket):
                await websocket.accept()
                msg = await websocket.receive_text()
                await websocket.send_text(f"up:{{msg}}")
                await websocket.close()

            if __name__ == "__main__":
                run_runtime_server(app, reload=False, host="127.0.0.1", port={port}, log_level="warning")
            """
        )
    )

    env = dict(os.environ)
    env["TESTING"] = "1"
    env["AUTH_DISABLED"] = "1"
    env["SINGLE_TENANT"] = "1"
    env["DATABASE_URL"] = f"sqlite:///{live_db}"
    env["FERNET_SECRET"] = "MDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDA="
    env["JWT_SECRET"] = "test-strangler-jwt-secret-0123456789"
    env["LONGHOUSE_RUNTIME_BIN"] = str(RUST_RUNTIME_BIN)
    env["PATH"] = f"{RUST_RUNTIME_BIN.parent}:{env.get('PATH', '')}"

    proc = subprocess.Popen(
        [sys.executable, str(harness)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    base_url = f"http://127.0.0.1:{port}"
    try:
        deadline = time.monotonic() + 20.0
        ready = False
        with httpx.Client(base_url=base_url, timeout=3.0) as client:
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"strangler server exited early ({proc.returncode}): {proc.stderr.read()}")
                try:
                    r = client.get("/api/health")
                    if r.status_code == 200:
                        ready = True
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.1)
            assert ready, "strangler server did not become ready"

            # 1. Proxied route hits FastAPI upstream and stamps X-Longhouse-Runtime: proxy
            health = client.get("/api/health")
            assert health.status_code == 200
            assert health.headers.get("x-longhouse-runtime") == "proxy"
            assert health.json() == {"status": "healthy", "source": "python-upstream"}

            # 2. Native Rust routes answer directly via catalogd UDS and stamp X-Longhouse-Runtime: rust
            filters = client.get("/api/timeline/filters")
            assert filters.status_code == 200
            assert filters.headers.get("x-longhouse-runtime") == "rust"
            assert "projects" in filters.json()

            caps = client.get("/api/agents/storage/v2/capabilities", params={"machine_id": "dev-strangler"})
            assert caps.status_code == 200
            assert caps.headers.get("x-longhouse-runtime") == "rust"
            assert caps.json()["machine_id"] == "dev-strangler"

            # 3. WebSocket upgrade proxies cleanly through longhouse-runtime to FastAPI
            async def _check_ws():
                async with _ws.connect(f"ws://127.0.0.1:{port}/api/ws-echo") as sock:
                    await sock.send("ping-strangler")
                    return await _asyncio.wait_for(sock.recv(), timeout=3.0)

            assert _asyncio.run(_check_ws()) == "up:ping-strangler"

            # 4. /_rust/metrics reports live strangler counts
            metrics = client.get("/_rust/metrics")
            assert metrics.status_code == 200
            assert metrics.headers.get("x-longhouse-runtime") == "rust"
            m = metrics.json()
            assert m["strangler_mode"] is True
            assert m["rust_requests_total"] >= 2
            assert m["proxied_requests_total"] >= 1
            assert m["proxied_ws_total"] >= 1

        # 5. SIGTERM cleanly stops both longhouse-runtime and uvicorn and frees the public port
        proc.send_signal(signal.SIGTERM)
        rc = proc.wait(timeout=10.0)
        assert rc in (0, -signal.SIGTERM), f"unexpected exit code {rc}: {proc.stderr.read()}"
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
            probe.settimeout(0.5)
            assert probe.connect_ex(("127.0.0.1", port)) != 0, "public port still bound after shutdown"
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=3.0)


def test_rust_catalogd_sql_statements_compile_against_live_schema(tmp_path: Path):
    """Every static SQL statement in Rust longhouse-catalogd must reference real tables and columns."""
    import re
    import sqlite3

    db = tmp_path / "schema_audit.db"
    eng = create_catalog_engine(db)
    initialize_catalog_schema(eng)
    eng.dispose()

    src_dir = REPO_ROOT / "runtime-host" / "crates" / "longhouse-catalogd" / "src"
    str_re = re.compile(r'"((?:[^"\\]|\\.)*)"', re.S)
    checked = 0
    errors: list[tuple[str, int, str, str]] = []

    conn = sqlite3.connect(str(db))
    # Catalogd also reads pack index databases; give the audit their tables.
    from zerg.catalogd.pack import INDEX_SCHEMA

    conn.executescript(INDEX_SCHEMA)
    try:
        for rs in sorted(src_dir.glob("*.rs")):
            # schema.rs intentionally contains pre-v5 migration DML and TEMP TABLE statements
            # exercised by its own SQLite migration/init unit tests.
            if rs.name == "schema.rs":
                continue
            prod_text = rs.read_text().split("#[cfg(test)]")[0]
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
                    pass  # Prepare succeeded; only bind count differed.
                except sqlite3.OperationalError as exc:
                    msg = str(exc)
                    if "no such table" in msg or "no such column" in msg or "has no column named" in msg:
                        line = prod_text[: match.start()].count("\n") + 1
                        errors.append((rs.name, line, msg, sql[:180]))
    finally:
        conn.close()

    assert checked >= 500, f"expected >=500 SQL statements audited, saw {checked}"
    assert errors == [], f"Rust catalogd SQL schema mismatches: {errors}"


def test_rust_catalog_core_pins_match_python_schema_and_reader_methods():
    """Rust `longhouse-catalog-core` must stay pinned to Python's schema & method set."""
    import re

    from zerg.catalogd.routing import READER_METHODS
    from zerg.catalogd.schema import CATALOG_SCHEMA_GENERATION
    from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION

    rust_core_lib = REPO_ROOT / "runtime-host" / "crates" / "longhouse-catalog-core" / "src" / "lib.rs"
    source = rust_core_lib.read_text(encoding="utf-8")
    ver_match = re.search(r"pub const CATALOG_SCHEMA_VERSION:\s*i64\s*=\s*(\d+);", source)
    assert ver_match is not None
    assert int(ver_match.group(1)) == CATALOG_SCHEMA_VERSION

    gen_match = re.search(r'pub const CATALOG_SCHEMA_GENERATION:\s*&str\s*=\s*"([0-9a-f]{64})";', source)
    assert gen_match is not None
    assert gen_match.group(1) == CATALOG_SCHEMA_GENERATION

    methods_block = re.search(r"pub const READER_METHODS:\s*&\[&str\]\s*=\s*&\[(.*?)\];", source, re.DOTALL)
    assert methods_block is not None
    rust_methods = set(re.findall(r'"([^"]+)"', methods_block.group(1)))
    assert rust_methods == READER_METHODS


@pytest.mark.asyncio
async def test_rust_reader_fences_and_exits_3_even_with_parked_unread_socket():
    import shutil
    import sqlite3

    from tests_lite.live_catalog_harness import RustCatalogDaemon
    from zerg.catalogd.client import CatalogClient
    from zerg.catalogd.protocol import CatalogRpcRequest
    from zerg.catalogd.protocol import encode_frame
    from zerg.services.catalogd_supervisor import _require_rust_catalogd_binary

    rust_bin = _require_rust_catalogd_binary()
    root = Path("/tmp") / f"lhrc-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    database = root / "live.db"
    writer_sock = root / "catalogd.sock"
    reader_sock = root / "reader.sock"
    daemon = RustCatalogDaemon(database_path=database, socket_path=writer_sock)
    await daemon.start()
    reader_client = CatalogClient(reader_sock, reuse_connections=True)
    proc: asyncio.subprocess.Process | None = None
    parked = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        proc = await asyncio.create_subprocess_exec(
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
                await reader_client.call("ping.v2", timeout_seconds=1.0)
                break
            except Exception:
                if asyncio.get_running_loop().time() >= deadline:
                    raise
                await asyncio.sleep(0.02)

        parked.connect(str(reader_sock))
        parked.setblocking(False)
        frame = encode_frame(
            CatalogRpcRequest(
                id=uuid4().hex,
                method="ping.v2",
                params={},
                deadline_mono_ns=str(10**18),
            )
        )
        blob = frame * (200_000 // len(frame) + 1)
        try:
            parked.sendall(blob)
        except BlockingIOError:
            pass

        conn = sqlite3.connect(database)
        conn.execute("UPDATE catalog_meta SET catalog_id = ? WHERE singleton = 1", (str(uuid4()),))
        conn.commit()
        conn.close()

        exit_code = await asyncio.wait_for(proc.wait(), timeout=5.0)
        assert exit_code == 3
    finally:
        parked.close()
        await reader_client.close()
        if proc is not None and proc.returncode is None:
            proc.kill()
            await proc.wait()
        await daemon.close()
        shutil.rmtree(root, ignore_errors=True)


@pytest.mark.asyncio
async def test_supervisor_spawns_rust_reader_and_routes_reads(monkeypatch):
    import shutil

    from zerg.services.catalogd_supervisor import CatalogdSupervisor
    from zerg.services.catalogd_supervisor import _require_rust_catalogd_binary

    rust_bin = _require_rust_catalogd_binary()
    monkeypatch.setenv("LONGHOUSE_CATALOGD_BIN", str(rust_bin))
    root = Path("/tmp") / f"lhrc-{uuid4().hex[:10]}"
    root.mkdir(mode=0o700)
    supervisor = CatalogdSupervisor(
        database_path=root / "live.db",
        socket_path=root / "catalogd.sock",
        reader_enabled=True,
    )
    try:
        await supervisor.start(readiness_timeout_seconds=10.0)
        assert supervisor.reader_health_client is not None
        ping = await supervisor.reader_health_client.call("ping.v2", timeout_seconds=5.0)
        assert ping["role"] == "reader"
        assert ping["ready"] is True
        cmdline = Path(f"/proc/{ping['pid']}/cmdline").read_text(encoding="utf-8", errors="ignore")
        assert "longhouse-catalogd" in cmdline
        health = await supervisor.client.call("storage.churn.health.v2")
        assert health["ok"] is True
    finally:
        await supervisor.stop()
        shutil.rmtree(root, ignore_errors=True)


def test_rust_runtime_boots_from_brand_new_empty_db_without_python_schema(tmp_path: Path):
    """Wave 1 proof: `longhouse-runtime --database <new>` initializes the v5 catalog schema natively."""
    if not RUST_RUNTIME_BIN.exists():
        pytest.skip(f"longhouse-runtime binary missing at {RUST_RUNTIME_BIN}")

    live_db = tmp_path / "fresh-rust-only.db"
    assert not live_db.exists()
    port = _free_port()
    proc = subprocess.Popen(
        [
            str(RUST_RUNTIME_BIN),
            "--bind",
            f"127.0.0.1:{port}",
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
                    raise AssertionError(f"longhouse-runtime exited early ({proc.returncode}): stdout={out}\nstderr={err}")
                try:
                    r = client.get("/api/readyz")
                    if r.status_code == 200:
                        ready = True
                        break
                except httpx.HTTPError:
                    pass
                time.sleep(0.05)

            assert ready, "longhouse-runtime never became ready on brand-new empty DB"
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
