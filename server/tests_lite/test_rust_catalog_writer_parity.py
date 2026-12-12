"""Cross-language parity tests for Rust `longhouse-catalogd --writer` vs Python `CatalogDaemon`.

Exercises the writer engine foundation (flock, ping.v2, schema.v2, writer.stats.v2)
and all 7 derived/projector write RPCs on identical cloned catalog databases.
"""

from __future__ import annotations

import asyncio
import os
import shutil
import subprocess
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest
from sqlalchemy import insert

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.models import SessionTombstone
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.embedding_space import EMBEDDING_PROJECTOR_ID

REPO_ROOT = Path(__file__).resolve().parents[2]
RUST_CATALOGD_BIN = REPO_ROOT / "runtime-host" / "target" / "debug" / "longhouse-catalogd"


def _strip_volatile(obj):
    if isinstance(obj, dict):
        out = {}
        for k, v in obj.items():
            if k in ("updated_at", "observed_at", "pid", "active_age_ms", "opened_at"):
                continue
            out[k] = _strip_volatile(v)
        return out
    if isinstance(obj, list):
        return [_strip_volatile(item) for item in obj]
    return obj


def _wait_for_socket(sock: Path, proc: subprocess.Popen, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            stdout, stderr = proc.communicate(timeout=1.0)
            raise RuntimeError(f"longhouse-catalogd exited early ({proc.returncode}): stdout={stdout!r} stderr={stderr!r}")
        if sock.exists():
            return
        time.sleep(0.02)
    raise TimeoutError(f"socket {sock} did not appear within {timeout}s")


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_projector_parity_and_flock(tmp_path: Path):
    base_db = tmp_path / "base.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    deleted_sid = str(uuid4())
    with engine.begin() as conn:
        conn.execute(
            insert(SessionTombstone.__table__).values(
                session_id=deleted_sid,
                deleted_at=datetime(2026, 12, 10, 0, 0, 0, tzinfo=UTC),
                deletion_revision=7,
                commit_seq=1,
            )
        )
    engine.dispose()

    py_db = tmp_path / "py.db"
    rs_db = tmp_path / "rs.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py.sock"
    rs_sock = tmp_path / "rs.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-parity-1",
            "--embedding-projector-id",
            EMBEDDING_PROJECTOR_ID,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        # Exclusive flock check: a second writer on the same DB must fail immediately.
        dup = subprocess.run(
            [
                str(RUST_CATALOGD_BIN),
                "--writer",
                "--database",
                str(rs_db),
                "--socket",
                str(tmp_path / "rs2.sock"),
            ],
            capture_output=True,
            text=True,
            timeout=5.0,
        )
        assert dup.returncode != 0
        assert "already held" in (dup.stderr + dup.stdout).lower()

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-parity-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:
                # 1. ping.v2 & schema.v2 & writer.stats.v2
                py_ping = await py_client.call("ping.v2", {})
                rs_ping = await rs_client.call("ping.v2", {})
                assert rs_ping["catalog_id"] == py_ping["catalog_id"]
                assert rs_ping["schema_generation"] == py_ping["schema_generation"]
                assert rs_ping["schema_version"] == py_ping["schema_version"]
                assert rs_ping["runtime_boot_id"] == "boot-parity-1"
                assert rs_ping["ready"] is True
                for key in (
                    "depth",
                    "derived_depth",
                    "derived_rejected",
                    "peak_depth",
                    "max_depth",
                    "active_label",
                    "active_age_ms",
                    "rejected_busy",
                    "expired_before_execution",
                ):
                    assert key in rs_ping["writer_admission"]

                py_schema = await py_client.call("schema.v2", {})
                rs_schema = await rs_client.call("schema.v2", {})
                assert rs_schema == py_schema

                py_stats = await py_client.call("writer.stats.v2", {})
                rs_stats = await rs_client.call("writer.stats.v2", {})
                assert rs_stats["histograms"]["exec"]["bounds"] == py_stats["histograms"]["exec"]["bounds"]
                assert len(rs_stats["histograms"]["exec"]["counts"]) == len(py_stats["histograms"]["exec"]["counts"])

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                async def assert_both_error(method: str, params: dict, expected_code: str):
                    with pytest.raises(CatalogRemoteError) as py_exc:
                        await py_client.call(method, params)
                    with pytest.raises(CatalogRemoteError) as rs_exc:
                        await rs_client.call(method, params)
                    assert py_exc.value.code == expected_code
                    assert rs_exc.value.code == expected_code

                t0 = datetime(2026, 12, 12, 12, 0, 0, tzinfo=UTC)
                s1 = str(uuid4())
                s2 = str(uuid4())

                # 2. advance_projector_state: deleted session -> session_deleted
                await assert_both_error(
                    "projector.state.advance.v2",
                    {
                        "projector": "search-v2",
                        "session_id": deleted_sid,
                        "desired_revision": 10,
                        "observed_at": t0.isoformat(),
                    },
                    "session_deleted",
                )

                # Advance s1 & s2 for search-v2 and s1 for embeddings
                for proj, sid, rev in [
                    ("search-v2", s1, 10),
                    ("search-v2", s2, 12),
                    (EMBEDDING_PROJECTOR_ID, s1, 10),
                ]:
                    py_r, rs_r = await call_both(
                        "projector.state.advance.v2",
                        {
                            "projector": proj,
                            "session_id": sid,
                            "desired_revision": rev,
                            "observed_at": t0.isoformat(),
                        },
                    )
                    assert _strip_volatile(rs_r) == _strip_volatile(py_r)

                # Idempotent no-op advance
                py_r, rs_r = await call_both(
                    "projector.state.advance.v2",
                    {
                        "projector": "search-v2",
                        "session_id": s1,
                        "desired_revision": 8,
                        "observed_at": t0.isoformat(),
                    },
                )
                assert _strip_volatile(rs_r) == _strip_volatile(py_r)
                assert rs_r["changed"] is False

                # 3. claim_projector_lag: embeddings cannot claim before search-v2 completes
                tok_emb_idle = str(uuid4())
                py_r, rs_r = await call_both(
                    "projector.state.claim.v2",
                    {
                        "projector": EMBEDDING_PROJECTOR_ID,
                        "worker_id": "emb-w1",
                        "claim_token": tok_emb_idle,
                        "now": t0.isoformat(),
                        "lease_seconds": 60,
                        "limit": 10,
                    },
                )
                assert rs_r == py_r
                assert rs_r["claimed"] == []

                # Claim search-v2
                tok1 = str(uuid4())
                py_r, rs_r = await call_both(
                    "projector.state.claim.v2",
                    {
                        "projector": "search-v2",
                        "worker_id": "search-w1",
                        "claim_token": tok1,
                        "now": t0.isoformat(),
                        "lease_seconds": 60,
                        "limit": 1,
                    },
                )
                assert _strip_volatile(rs_r) == _strip_volatile(py_r)
                assert len(rs_r["claimed"]) == 1
                claimed_sid = rs_r["claimed"][0]["session_id"]
                claimed_rev = int(rs_r["claimed"][0]["claimed_revision"])

                # Exact replay with same token + worker
                py_r, rs_r = await call_both(
                    "projector.state.claim.v2",
                    {
                        "projector": "search-v2",
                        "worker_id": "search-w1",
                        "claim_token": tok1,
                        "now": t0.isoformat(),
                        "lease_seconds": 60,
                        "limit": 1,
                    },
                )
                assert _strip_volatile(rs_r) == _strip_volatile(py_r)
                assert rs_r["exact_replay"] is True

                # Conflict with different worker_id
                await assert_both_error(
                    "projector.state.claim.v2",
                    {
                        "projector": "search-v2",
                        "worker_id": "search-w2",
                        "claim_token": tok1,
                        "now": t0.isoformat(),
                        "lease_seconds": 60,
                        "limit": 1,
                    },
                    "conflict",
                )

                # 4. complete_projector_claim + replay + conflict
                t1 = t0 + timedelta(seconds=5)
                py_r, rs_r = await call_both(
                    "projector.state.complete.v2",
                    {
                        "projector": "search-v2",
                        "session_id": claimed_sid,
                        "claim_token": tok1,
                        "completed_revision": claimed_rev,
                        "completed_at": t1.isoformat(),
                    },
                )
                assert _strip_volatile(rs_r) == _strip_volatile(py_r)
                assert rs_r["changed"] is True
                # search-v2 sets 60s settle retry_at
                assert rs_r["state"]["retry_at"] == (t1 + timedelta(seconds=60)).isoformat()

                # Replay completion
                py_r, rs_r = await call_both(
                    "projector.state.complete.v2",
                    {
                        "projector": "search-v2",
                        "session_id": claimed_sid,
                        "claim_token": tok1,
                        "completed_revision": claimed_rev,
                        "completed_at": t1.isoformat(),
                    },
                )
                assert _strip_volatile(rs_r) == _strip_volatile(py_r)
                assert rs_r["exact_replay"] is True

                # 5. Now embeddings can claim s1 if s1 was the completed session
                if claimed_sid == s1:
                    tok_emb = str(uuid4())
                    py_r, rs_r = await call_both(
                        "projector.state.claim.v2",
                        {
                            "projector": EMBEDDING_PROJECTOR_ID,
                            "worker_id": "emb-w1",
                            "claim_token": tok_emb,
                            "now": t1.isoformat(),
                            "lease_seconds": 60,
                            "limit": 10,
                        },
                    )
                    assert _strip_volatile(rs_r) == _strip_volatile(py_r)
                    assert len(rs_r["claimed"]) == 1

                    # 6. fail_projector_claim (transient) + exact replay
                    py_r, rs_r = await call_both(
                        "projector.state.fail.v2",
                        {
                            "projector": EMBEDDING_PROJECTOR_ID,
                            "session_id": s1,
                            "claim_token": tok_emb,
                            "error_code": "transient_timeout",
                            "error_message": "model busy",
                            "failed_at": t1.isoformat(),
                            "retry_at": (t1 + timedelta(seconds=30)).isoformat(),
                        },
                    )
                    assert _strip_volatile(rs_r) == _strip_volatile(py_r)
                    assert rs_r["state"]["failure_count"] == 1

                    py_r, rs_r = await call_both(
                        "projector.state.fail.v2",
                        {
                            "projector": EMBEDDING_PROJECTOR_ID,
                            "session_id": s1,
                            "claim_token": tok_emb,
                            "error_code": "transient_timeout",
                            "error_message": "model busy",
                            "failed_at": t1.isoformat(),
                            "retry_at": (t1 + timedelta(seconds=30)).isoformat(),
                        },
                    )
                    assert _strip_volatile(rs_r) == _strip_volatile(py_r)
                    assert rs_r["exact_replay"] is True

                # 7. requeue_projector_states (missing -> not_found, then valid cascade)
                await assert_both_error(
                    "projector.state.requeue.v2",
                    {
                        "projector": "search-v2",
                        "session_ids": [str(uuid4())],
                        "observed_at": t1.isoformat(),
                    },
                    "not_found",
                )
                py_r, rs_r = await call_both(
                    "projector.state.requeue.v2",
                    {
                        "projector": "search-v2",
                        "session_ids": [s1, s2],
                        "observed_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["changed"] is True

                # 8. bind_projector_store (initial + idempotent)
                store_id = str(uuid4())
                py_r, rs_r = await call_both(
                    "projector.store.bind.v2",
                    {
                        "projector": "search-v2",
                        "store_id": store_id,
                        "schema_generation": "gen-v1",
                        "observed_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["changed"] is True

                py_r, rs_r = await call_both(
                    "projector.store.bind.v2",
                    {
                        "projector": "search-v2",
                        "store_id": store_id,
                        "schema_generation": "gen-v1",
                        "observed_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["changed"] is False

                # 9. render.shadow.record.v2 (skips tombstoned session)
                py_r, rs_r = await call_both(
                    "render.shadow.record.v2",
                    {
                        "results": [
                            {
                                "envelope_id": "a" * 64,
                                "session_id": s1,
                                "provider": "claude",
                                "source_epoch": "ep-1",
                                "range_start": 0,
                                "outcome": "match",
                                "detail": "x" * 4500,
                                "normalizer_revision": "rev-1",
                                "elapsed_us": 123,
                            },
                            {
                                "envelope_id": "b" * 64,
                                "session_id": deleted_sid,
                                "provider": "claude",
                                "source_epoch": "ep-2",
                                "range_start": 0,
                                "outcome": "match",
                                "detail": None,
                                "normalizer_revision": "rev-1",
                                "elapsed_us": 50,
                            },
                        ]
                    },
                )
                assert rs_r == py_r == {"recorded": 1}

                # Confirm writer.stats.v2 recorded all writes
                rs_stats_after = await rs_client.call("writer.stats.v2", {})
                assert rs_stats_after["writer"]["labels"]["advance_projector_state"]["n"] >= 3
                assert rs_stats_after["writer"]["labels"]["record_render_shadow"]["n"] == 1
            finally:
                await py_daemon.close()

        asyncio.run(run_scenario())
    finally:
        rs_proc.terminate()
        try:
            rs_proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            rs_proc.kill()
            rs_proc.wait(timeout=2.0)
