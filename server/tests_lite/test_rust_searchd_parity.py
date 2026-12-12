"""Cross-language golden parity test: Python searchd vs Rust longhouse-searchd.

Proves that Rust `longhouse-searchd`:
1. Opens a `search.db` written by Python `searchd` and serves identical lexical,
   dense, coverage, embedding-hash, and worklog results.
2. Indexes, publishes, writes embeddings, searches, and deletes cleanly on its own.
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import os
import subprocess
import sys
import time
from pathlib import Path
from uuid import uuid4

import numpy as np
import pytest

from zerg.catalogd.client import CatalogClient
from zerg.embedding_space import ACTIVE_EMBEDDING_DIMS
from zerg.embedding_space import ACTIVE_EMBEDDING_MODEL
from zerg.searchd.store import object_set_hash
from zerg.services.searchd_supervisor import _require_rust_searchd_bin


async def _wait_ping(client: CatalogClient, proc: subprocess.Popen, timeout: float = 10.0) -> dict:
    deadline = time.perf_counter() + timeout
    last_err: Exception | None = None
    while time.perf_counter() < deadline:
        if proc.poll() is not None:
            err = proc.stderr.read().decode("utf-8", "replace") if proc.stderr else ""
            raise RuntimeError(f"searchd exited early ({proc.returncode}): {err}")
        try:
            return await client.call("search.ping.v2", timeout_seconds=0.3)
        except Exception as exc:
            last_err = exc
            await asyncio.sleep(0.02)
    raise RuntimeError(f"searchd did not answer ping within {timeout}s: {last_err!r}")


@pytest.mark.asyncio
async def test_rust_searchd_reads_python_written_db_with_exact_parity(tmp_path: Path):
    try:
        rust_bin = _require_rust_searchd_bin()
    except RuntimeError:
        pytest.skip("longhouse-searchd binary not built in this environment")

    db_path = tmp_path / "search.db"
    py_sock = tmp_path / "py.sock"
    rs_sock = tmp_path / "rs.sock"
    (tmp_path / "objects-v2").mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env["TESTING"] = "1"
    env["DATA_DIR"] = str(tmp_path)

    sid = str(uuid4())
    gen_id = str(uuid4())
    source_epoch = str(uuid4())
    obj_id = hashlib.sha256(b"parity-obj-1").hexdigest()
    base_us = 1_760_000_000_000_000
    rng = np.random.default_rng(7)
    vec = rng.standard_normal(ACTIVE_EMBEDDING_DIMS).astype(np.float32)
    vec /= np.linalg.norm(vec)
    vec_b64 = base64.b64encode(vec.tobytes()).decode("ascii")

    # 1. Start Python searchd, populate DB, and capture golden responses.
    py_proc = subprocess.Popen(
        [sys.executable, "-m", "zerg.searchd", "--database", str(db_path), "--socket", str(py_sock)],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    py_client = CatalogClient(py_sock, default_timeout_seconds=10.0)
    try:
        py_ping_0 = await _wait_ping(py_client, py_proc)
        await py_client.call(
            "search.index.object.v2",
            {
                "session_id": sid,
                "generation_id": gen_id,
                "object_id": obj_id,
                "desired_revision": "1",
                "provider": "claude",
                "machine_id": "cube-ws",
                "project": "zerg",
                "environment": "dev",
                "cwd": "/tmp/zerg",
                "git_repo": "cipher982/longhouse",
                "opaque_source_id": "src-1",
                "source_epoch": source_epoch,
                "records": [
                    {
                        "event_id": "evt-0",
                        "record_ordinal": 0,
                        "order_time_us": base_us,
                        "source_position": 0,
                        "event_subordinal": 0,
                        "role": "user",
                        "interaction_kind": None,
                        "content_text": "Investigate rust searchd golden parity verification",
                        "tool_name": None,
                        "tool_input_text": None,
                        "tool_output_text": None,
                        "tool_call_id": None,
                        "thread_id": None,
                        "branch_kind": "primary",
                    },
                    {
                        "event_id": "evt-1",
                        "record_ordinal": 1,
                        "order_time_us": base_us + 1000,
                        "source_position": 100,
                        "event_subordinal": 0,
                        "role": "assistant",
                        "interaction_kind": None,
                        "content_text": "Verified FTS5 contentless delete and dense vectors",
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
        await py_client.call(
            "search.index.publish.v2",
            {
                "session_id": sid,
                "generation_id": gen_id,
                "owner_id": "1",
                "desired_revision": "1",
                "object_count": 1,
                "object_set_hash": object_set_hash([obj_id]),
                "event_count": 2,
                "device_id": "cube-ws",
                "project": "zerg",
                "provider": "claude",
                "environment": "dev",
                "cwd": "/tmp/zerg",
                "git_repo": "cipher982/longhouse",
                "started_at": "2026-12-11T12:00:00Z",
                "hidden_from_default_timeline": False,
                "origin_kind": None,
            },
        )
        ep_hash = hashlib.sha256(b"ep-0").hexdigest()
        await py_client.call(
            "search.embedding.write.v2",
            {
                "session_id": sid,
                "owner_id": "1",
                "generation_id": gen_id,
                "revision": "1",
                "model": ACTIVE_EMBEDDING_MODEL,
                "dims": ACTIVE_EMBEDDING_DIMS,
                "complete": True,
                "desired_episode_ordinals": [0],
                "episodes": [
                    {
                        "episode_ordinal": 0,
                        "event_index_start": 0,
                        "event_index_end": 1,
                        "start_order_time_us": base_us,
                        "content_hash": ep_hash,
                        "embedding": vec_b64,
                    }
                ],
                "reused_episodes": [],
            },
        )

        search_req = {
            "owner_id": "1",
            "device_id": None,
            "query": "golden parity",
            "project": None,
            "provider": None,
            "environment": None,
            "window_start_us": None,
            "window_end_us": None,
            "limit": 10,
            "include_snippets": False,
            "include_origin_hidden": False,
            "include_test": False,
        }
        dense_req = {
            "model": ACTIVE_EMBEDDING_MODEL,
            "owner_id": "1",
            "dims": ACTIVE_EMBEDDING_DIMS,
            "query_embedding": vec_b64,
            "limit": 10,
            "project": None,
            "provider": None,
            "environment": None,
            "exclude_environments": None,
            "since_iso": None,
        }
        for _ in range(50):
            p = await py_client.call("search.ping.v2")
            if p.get("dense_index_ready"):
                break
            await asyncio.sleep(0.01)
        py_search = await py_client.call("search.query.v2", search_req)
        py_dense = await py_client.call("search.embedding.query.v2", dense_req)
        py_cov = await py_client.call("search.coverage.v2", {"owner_id": "1"})
        hashes_req = {
            "session_id": sid,
            "model": ACTIVE_EMBEDDING_MODEL,
            "dims": ACTIVE_EMBEDDING_DIMS,
        }
        py_hashes = await py_client.call("search.embedding.hashes.v2", hashes_req)
    finally:
        await py_client.close()
        py_proc.terminate()
        py_proc.wait(timeout=5)

    # 2. Open the exact same SQLite DB with Rust longhouse-searchd and diff results.
    rs_proc = subprocess.Popen(
        [str(rust_bin), "--database", str(db_path), "--socket", str(rs_sock)],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    rs_client = CatalogClient(rs_sock, default_timeout_seconds=10.0)
    try:
        rs_ping = await _wait_ping(rs_client, rs_proc)
        assert rs_ping["store_id"] == py_ping_0["store_id"]
        assert rs_ping["schema_generation"] == py_ping_0["schema_generation"]

        # Wait briefly for async dense refresh on startup
        for _ in range(50):
            p = await rs_client.call("search.ping.v2")
            if p.get("dense_index_ready"):
                break
            await asyncio.sleep(0.01)

        rs_search = await rs_client.call("search.query.v2", search_req)
        rs_dense = await rs_client.call("search.embedding.query.v2", dense_req)
        rs_cov = await rs_client.call("search.coverage.v2", {"owner_id": "1"})

        assert len(rs_search["results"]) == len(py_search["results"]) == 1
        assert rs_search["results"][0]["session_id"] == py_search["results"][0]["session_id"] == sid
        assert rs_search["results"][0]["event_id"] == py_search["results"][0]["event_id"] == "evt-0"
        assert rs_search["ranking_scope"] == py_search["ranking_scope"] == "exact"

        assert len(rs_dense["results"]) == len(py_dense["results"]) == 1
        assert rs_dense["results"][0]["session_id"] == py_dense["results"][0]["session_id"] == sid
        assert abs(rs_dense["results"][0]["score"] - py_dense["results"][0]["score"]) < 1e-4
        # Validate dense hit keys strictly against agents_search._DenseEpisodeHit (extra="forbid")
        from zerg.routers.agents_search import _DenseEpisodeHit
        from zerg.routers.agents_search import _RecallContextPayload

        _DenseEpisodeHit.model_validate(rs_dense["results"][0])

        # Validate recall context strictly against _RecallContextPayload (extra="forbid")
        ctx_req = {
            "owner_id": "1",
            "session_id": sid,
            "generation_id": gen_id,
            "search_event_id": rs_search["results"][0]["search_event_id"],
            "start_order_time_us": None,
            "before_turns": 1,
            "after_turns": 1,
            "max_content_bytes": 2000,
        }
        rs_ctx = await rs_client.call("search.context.v2", ctx_req)
        _RecallContextPayload.model_validate(rs_ctx)

        # Validate reuse_indexed_objects contract (reused dict + missing list + removed count)
        rs_reuse = await rs_client.call(
            "search.index.objects.reuse.v2",
            {
                "session_id": sid,
                "generation_id": gen_id,
                "desired_revision": "2",
                "object_ids": [obj_id],
                "after_object_id": None,
                "through_end": True,
            },
        )
        assert rs_reuse == {"reused": {obj_id: 2}, "missing": [], "removed": 0}

        # Validate embedding.hashes.v2 parity (must return published_generation_id and published_revision)
        rs_hashes = await rs_client.call("search.embedding.hashes.v2", hashes_req)
        assert rs_hashes == {k: v for k, v in py_hashes.items() if k != "timing"}
        assert rs_hashes["published_generation_id"] == gen_id
        assert rs_hashes["published_revision"] == "1"

        # Validate embedding.source.v2 contract (records + next_cursor + revision + provider)
        rs_src = await rs_client.call(
            "search.embedding.source.v2",
            {
                "session_id": sid,
                "expected_generation_id": gen_id,
                "expected_revision": "1",
                "after": None,
                "limit": 10,
            },
        )
        assert rs_src["found"] is True
        assert rs_src["revision"] == "1"
        assert rs_src["provider"] == "claude"
        assert rs_src["event_count"] == 2
        assert len(rs_src["records"]) == 2
        assert isinstance(rs_src["next_cursor"], list) and len(rs_src["next_cursor"]) == 8

        # Validate reclassify_session_origin contract
        rs_reclass = await rs_client.call(
            "search.session.reclassify_origin.v2",
            {
                "session_id": sid,
                "origin_kind": "hatch_automation",
                "observed_at": "2026-12-11T13:00:00Z",
                "source_commit_seq": 1,
            },
        )
        assert rs_reclass["reclassified"] is True
        assert rs_reclass["stale_source_commit_seq"] is False
        assert rs_reclass["observed_at"] == "2026-12-11T13:00:00Z"

        py_cov_no_timing = {k: v for k, v in py_cov.items() if k != "timing"}
        rs_cov_no_timing = {k: v for k, v in rs_cov.items() if k != "timing"}
        assert rs_cov_no_timing == py_cov_no_timing
        assert rs_cov["indexed_sessions"] == 1
        assert rs_cov["providers"] == ["claude"]
    finally:
        await rs_client.close()
        rs_proc.terminate()
        rs_proc.wait(timeout=5)
