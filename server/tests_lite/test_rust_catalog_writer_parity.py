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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_accounts_devices_presence_apns_parity(tmp_path: Path):
    base_db = tmp_path / "base_acct.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    engine.dispose()

    py_db = tmp_path / "py_acct.db"
    rs_db = tmp_path / "rs_acct.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_acct.sock"
    rs_sock = tmp_path / "rs_acct.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-acct-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-acct-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                def strip_ts(obj):
                    if isinstance(obj, dict):
                        return {
                            k: strip_ts(v)
                            for k, v in obj.items()
                            if k not in ("created_at", "updated_at", "last_login", "last_used_at", "revoked_at")
                        }
                    if isinstance(obj, list):
                        return [strip_ts(x) for x in obj]
                    return obj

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

                # 1. ensure_single_tenant_owner (create trial owner, then adopt to real email)
                py_r, rs_r = await call_both(
                    "auth.single_tenant.ensure.v2",
                    {"email": "local@zerg", "provider": "local", "provider_user_id": None},
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["created"] is True
                owner_id = rs_r["user"]["id"]

                py_r, rs_r = await call_both(
                    "auth.single_tenant.ensure.v2",
                    {"email": "owner@example.com", "provider": "google", "provider_user_id": "g-1"},
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["user"]["email"] == "owner@example.com"

                # Mismatching email after adoption -> conflict
                await assert_both_error(
                    "auth.single_tenant.ensure.v2",
                    {"email": "other@example.com", "provider": "google", "provider_user_id": "g-2"},
                    "conflict",
                )

                # 2. auth.user.get.v2 (touch_last_login=True stamps once, then no-op)
                py_r, rs_r = await call_both("auth.user.get.v2", {"user_id": owner_id, "touch_last_login": True})
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["changed"] is True

                py_r, rs_r = await call_both("auth.user.get.v2", {"user_id": owner_id, "touch_last_login": True})
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["changed"] is False

                # 3. auth.user.update.v2
                py_r, rs_r = await call_both(
                    "auth.user.update.v2",
                    {
                        "user_id": owner_id,
                        "display_name": "David",
                        "avatar_url": None,
                        "prefs": {"theme": "dark"},
                        "update_mask": ["display_name", "prefs"],
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["changed"] is True

                # 4. auth.user.resolve_cp.v2 (unverified link conflict, then verified link)
                await assert_both_error(
                    "auth.user.resolve_cp.v2",
                    {
                        "cp_user_id": 42,
                        "email": "owner@example.com",
                        "email_verified": False,
                        "display_name": "David",
                        "avatar_url": None,
                    },
                    "conflict",
                )
                py_r, rs_r = await call_both(
                    "auth.user.resolve_cp.v2",
                    {
                        "cp_user_id": 42,
                        "email": "owner@example.com",
                        "email_verified": True,
                        "display_name": "David",
                        "avatar_url": "https://example.com/a.png",
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["changed"] is True

                # 5. auth.user.resolve_local.v2 (existing email match + adopt)
                py_r, rs_r = await call_both(
                    "auth.user.resolve_local.v2",
                    {
                        "email": "owner@example.com",
                        "provider": "local",
                        "provider_user_id": None,
                        "role": "ADMIN",
                        "adopt_existing": False,
                        "require_email_match": True,
                        "max_users": 1,
                        "promote_role": True,
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)

                # 6. Device tokens: create, exact replay, validate, resolve, revoke
                tid = str(uuid4())
                thash = "1" * 64
                py_r, rs_r = await call_both(
                    "auth.device.create.v2",
                    {"owner_id": owner_id, "token_id": tid, "device_id": "cinder", "token_hash": thash},
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["created"] is True

                # Exact replay
                py_r, rs_r = await call_both(
                    "auth.device.create.v2",
                    {"owner_id": owner_id, "token_id": tid, "device_id": "cinder", "token_hash": thash},
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["exact_replay"] is True

                # Validate & resolve
                py_r, rs_r = await call_both("auth.device.validate.v2", {"token_hash": thash})
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["valid"] is True

                py_r, rs_r = await call_both(
                    "auth.device.resolve.v2",
                    {"token_hash": thash, "touch_last_used": True, "touch_interval_seconds": 60},
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["valid"] is True

                # Revoke & re-validate
                py_r, rs_r = await call_both("auth.device.revoke.v2", {"owner_id": owner_id, "token_id": tid})
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["changed"] is True

                py_r, rs_r = await call_both("auth.device.validate.v2", {"token_hash": thash})
                assert rs_r == py_r
                assert rs_r["valid"] is False

                # 7. Refresh sessions: create, rotate, exact_replay, rotate again, stale_replay, revoke_family
                t0 = datetime(2026, 12, 12, 12, 0, 0, tzinfo=UTC)
                h1 = "a" * 64
                h2 = "b" * 64
                h3 = "c" * 64
                py_r, rs_r = await call_both(
                    "auth.refresh.create.v2",
                    {
                        "user_id": owner_id,
                        "token_hash": h1,
                        "family_id": "fam-1",
                        "parent_id": None,
                        "created_at": t0.isoformat(),
                        "idle_expires_at": (t0 + timedelta(days=7)).isoformat(),
                        "absolute_expires_at": (t0 + timedelta(days=30)).isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["created"] is True

                t1 = t0 + timedelta(seconds=10)
                py_r, rs_r = await call_both(
                    "auth.refresh.rotate.v2",
                    {
                        "token_hash": h1,
                        "next_token_hash": h2,
                        "now": t1.isoformat(),
                        "idle_expires_at": (t1 + timedelta(days=7)).isoformat(),
                        "reuse_grace_seconds": 30,
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["status"] == "rotated"

                # Exact replay within grace
                py_r, rs_r = await call_both(
                    "auth.refresh.rotate.v2",
                    {
                        "token_hash": h1,
                        "next_token_hash": h2,
                        "now": (t1 + timedelta(seconds=2)).isoformat(),
                        "idle_expires_at": (t1 + timedelta(days=7)).isoformat(),
                        "reuse_grace_seconds": 30,
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["status"] == "exact_replay"

                # Rotate h2 -> h3, then replay h1 -> stale_replay
                t2 = t1 + timedelta(seconds=5)
                py_r, rs_r = await call_both(
                    "auth.refresh.rotate.v2",
                    {
                        "token_hash": h2,
                        "next_token_hash": h3,
                        "now": t2.isoformat(),
                        "idle_expires_at": (t2 + timedelta(days=7)).isoformat(),
                        "reuse_grace_seconds": 30,
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["status"] == "rotated"

                py_r, rs_r = await call_both(
                    "auth.refresh.rotate.v2",
                    {
                        "token_hash": h1,
                        "next_token_hash": h2,
                        "now": (t2 + timedelta(seconds=1)).isoformat(),
                        "idle_expires_at": (t2 + timedelta(days=7)).isoformat(),
                        "reuse_grace_seconds": 30,
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["status"] == "stale_replay"
                assert rs_r["current_token_hash"] == h3

                py_r, rs_r = await call_both(
                    "auth.refresh.revoke_family.v2",
                    {"token_hash": h3, "now": (t2 + timedelta(seconds=2)).isoformat()},
                )
                assert rs_r == py_r
                assert rs_r["revoked_count"] == 3

                # 8. Notification presence upsert + conflict + visible read
                py_r, rs_r = await call_both(
                    "notification.presence.upsert.v2",
                    {
                        "owner_id": owner_id,
                        "client_id": "web-client-1234",
                        "client_type": "web",
                        "visible": True,
                        "route": "/timeline",
                        "session_id": None,
                        "observed_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r

                await assert_both_error(
                    "notification.presence.upsert.v2",
                    {
                        "owner_id": owner_id,
                        "client_id": "web-client-1234",
                        "client_type": "web",
                        "visible": False,
                        "route": "/timeline",
                        "session_id": None,
                        "observed_at": t1.isoformat(),
                    },
                    "conflict",
                )

                py_r, rs_r = await call_both(
                    "notification.presence.visible.read.v2",
                    {"owner_id": owner_id, "threshold": t0.isoformat()},
                )
                assert rs_r == py_r
                assert rs_r["visible"] is True

                # 9. Machine presence + sleeps
                py_r, rs_r = await call_both(
                    "machine.presence.upsert.v2",
                    {
                        "owner_id": owner_id,
                        "device_id": "cinder",
                        "state": "active",
                        "source": "iokit",
                        "idle_seconds": 12,
                        "measured_at": t1.isoformat(),
                        "received_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r

                py_r, rs_r = await call_both(
                    "machine.sleeps.record.v2",
                    {
                        "owner_id": owner_id,
                        "device_id": "cinder",
                        "received_at": t2.isoformat(),
                        "sleeps": [
                            {"slept_at": t0.isoformat(), "woke_at": t1.isoformat()},
                        ],
                    },
                )
                assert rs_r == py_r
                assert rs_r["recorded"] == 1

                # 10. APNs device + live activity upsert/end
                reg1 = str(uuid4())
                py_r, rs_r = await call_both(
                    "notification.apns.device.upsert.v2",
                    {
                        "registration_id": reg1,
                        "owner_id": owner_id,
                        "platform": "ios",
                        "device_token": "apns-tok-1",
                        "push_environment": "production",
                        "app_build_id": "100",
                        "observed_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r

                reg2 = str(uuid4())
                act_sid = str(uuid4())
                py_r, rs_r = await call_both(
                    "notification.apns.live_activity.upsert.v2",
                    {
                        "registration_id": reg2,
                        "owner_id": owner_id,
                        "session_id": act_sid,
                        "activity_id": "act-1",
                        "push_token": "la-tok-1",
                        "push_environment": "production",
                        "app_build_id": "100",
                        "observed_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r

                py_r, rs_r = await call_both(
                    "notification.apns.live_activity.end.v2",
                    {"owner_id": owner_id, "activity_id": "act-1", "ended_at": t2.isoformat()},
                )
                assert rs_r == py_r
                assert rs_r["found"] is True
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_storage_writes_parity(tmp_path: Path):
    base_db = tmp_path / "base_sw.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    engine.dispose()

    py_db = tmp_path / "py_sw.db"
    rs_db = tmp_path / "rs_sw.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_sw.sock"
    rs_sock = tmp_path / "rs_sw.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-sw-1",
            "--embedding-projector-id",
            EMBEDDING_PROJECTOR_ID,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-sw-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                def strip_ts(obj):
                    if isinstance(obj, dict):
                        return {k: strip_ts(v) for k, v in obj.items() if k not in ("created_at", "updated_at")}
                    if isinstance(obj, list):
                        return [strip_ts(x) for x in obj]
                    return obj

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
                t1 = t0 + timedelta(seconds=10)
                ep1 = str(uuid4())
                ep2 = str(uuid4())

                # 1. storage.source_epoch.open.v2 (open + replay + conflict + replace)
                base_ep = {
                    "tenant_id": "tenant-1",
                    "machine_id": "cinder",
                    "provider": "claude",
                    "opaque_source_id": "src/a.jsonl",
                    "source_epoch": ep1,
                    "range_kind": "byte_offset",
                    "predecessor_source_epoch": None,
                    "opened_at": t0.isoformat(),
                }
                py_r, rs_r = await call_both("storage.source_epoch.open.v2", base_ep)
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["created"] is True

                py_r, rs_r = await call_both("storage.source_epoch.open.v2", base_ep)
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["exact_replay"] is True

                # Opening second epoch without predecessor -> source_epoch_conflict
                await assert_both_error(
                    "storage.source_epoch.open.v2",
                    {**base_ep, "source_epoch": ep2, "opened_at": t1.isoformat()},
                    "source_epoch_conflict",
                )

                # Opening second epoch with predecessor -> replaces ep1
                py_r, rs_r = await call_both(
                    "storage.source_epoch.open.v2",
                    {
                        **base_ep,
                        "source_epoch": ep2,
                        "predecessor_source_epoch": ep1,
                        "opened_at": t1.isoformat(),
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["created"] is True

                # 2. storage.media.commit.v2 (missing -> present + replay + delete conflict)
                mhash = "e" * 64
                sid = str(uuid4())
                py_r, rs_r = await call_both(
                    "storage.media.commit.v2",
                    {
                        "media_hash": mhash,
                        "state": "missing",
                        "mime_type": "image/png",
                        "byte_size": None,
                        "object_path": None,
                        "session_refs": [{"session_id": sid, "envelope_id": None, "ref_key": "img-1"}],
                        "observed_at": t0.isoformat(),
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["created"] is True

                py_r, rs_r = await call_both(
                    "storage.media.commit.v2",
                    {
                        "media_hash": mhash,
                        "state": "present",
                        "mime_type": "image/png",
                        "byte_size": 1024,
                        "object_path": f"media/{mhash}.png",
                        "session_refs": [{"session_id": sid, "envelope_id": None, "ref_key": "img-1"}],
                        "observed_at": t1.isoformat(),
                        "width": 640,
                        "height": 480,
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["changed"] is True

                # Deleting media while active ref exists -> conflict
                await assert_both_error(
                    "storage.media.commit.v2",
                    {
                        "media_hash": mhash,
                        "state": "deleted",
                        "mime_type": None,
                        "byte_size": None,
                        "object_path": None,
                        "session_refs": [],
                        "observed_at": t1.isoformat(),
                    },
                    "conflict",
                )

                # 3. storage.session.delete.v2 (retires media ref + replay)
                del_id = str(uuid4())
                py_r, rs_r = await call_both(
                    "storage.session.delete.v2",
                    {
                        "session_id": sid,
                        "deletion_id": del_id,
                        "reason": "user_delete",
                        "deleted_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["changed"] is True
                assert rs_r["retired_media_refs"] == 1

                # Exact replay
                py_r, rs_r = await call_both(
                    "storage.session.delete.v2",
                    {
                        "session_id": sid,
                        "deletion_id": del_id,
                        "reason": "user_delete",
                        "deleted_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["exact_replay"] is True

                # Media commit against deleted session -> session_deleted
                await assert_both_error(
                    "storage.media.commit.v2",
                    {
                        "media_hash": "f" * 64,
                        "state": "missing",
                        "mime_type": "image/png",
                        "byte_size": None,
                        "object_path": None,
                        "session_refs": [{"session_id": sid, "envelope_id": None, "ref_key": "img-2"}],
                        "observed_at": t1.isoformat(),
                    },
                    "session_deleted",
                )

                # Now media has no active refs -> deleting media succeeds
                py_r, rs_r = await call_both(
                    "storage.media.commit.v2",
                    {
                        "media_hash": mhash,
                        "state": "deleted",
                        "mime_type": None,
                        "byte_size": None,
                        "object_path": None,
                        "session_refs": [],
                        "observed_at": t1.isoformat(),
                    },
                )
                assert strip_ts(rs_r) == strip_ts(py_r)
                assert rs_r["media"]["state"] == "deleted"

                # 4. storage.raw.reclaim.plan.v2 & storage.raw.reclaim.mark.v2
                py_r, rs_r = await call_both(
                    "storage.raw.reclaim.plan.v2",
                    {"retired_before": t1.isoformat(), "after_source": None, "max_objects": 100},
                )
                assert rs_r == py_r

                py_r, rs_r = await call_both(
                    "storage.raw.reclaim.mark.v2",
                    {
                        "envelope_ids": ["a" * 64],
                        "proof_envelope_ids": ["b" * 64],
                        "retired_before": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["stale_proof"] is True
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_directed_and_prefs_parity(tmp_path: Path):
    from zerg.models.live_store import LiveSession
    from zerg.models.live_store import LiveSessionCatalog
    from zerg.models.live_store import LiveSessionInputReceipt

    base_db = tmp_path / "base_dp.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    t0 = datetime(2026, 12, 12, 12, 0, 0, tzinfo=UTC)
    s1 = str(uuid4())
    s2 = str(uuid4())
    rec1 = str(uuid4())
    rec2 = str(uuid4())

    with engine.begin() as conn:
        for sid in (s1, s2):
            conn.execute(
                insert(LiveSession.__table__).values(
                    session_id=sid,
                    owner_id=1,
                    provider="claude",
                    started_at=t0,
                    updated_at=t0,
                )
            )
            conn.execute(
                insert(LiveSessionCatalog.__table__).values(
                    session_id=sid,
                    provider="claude",
                    environment="production",
                    started_at=t0,
                    last_console_result_at=t0 + timedelta(seconds=30),
                    updated_at=t0,
                )
            )
        for rid, crid in ((rec1, "req-r1"), (rec2, "req-r2")):
            conn.execute(
                insert(LiveSessionInputReceipt.__table__).values(
                    id=rid,
                    owner_id=1,
                    session_id=s2,
                    provider="claude",
                    text="hello",
                    intent="send",
                    status="queued",
                    client_request_id=crid,
                    origin="user",
                    created_at=t0,
                    updated_at=t0,
                )
            )
    engine.dispose()

    py_db = tmp_path / "py_dp.db"
    rs_db = tmp_path / "rs_dp.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_dp.sock"
    rs_sock = tmp_path / "rs_dp.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-dp-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-dp-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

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

                # Create active owner user_id=1 on both
                py_o, rs_o = await call_both(
                    "auth.single_tenant.ensure.v2",
                    {"email": "dp@example.com", "provider": "local", "provider_user_id": None},
                )
                owner_id = rs_o["user"]["id"]
                assert owner_id == py_o["user"]["id"] == 1

                t1 = t0 + timedelta(seconds=10)
                t2 = t0 + timedelta(seconds=60)

                # 1. session.preferences.update.v2
                py_r, rs_r = await call_both(
                    "session.preferences.update.v2",
                    {
                        "session_id": s1,
                        "owner_id": owner_id,
                        "observed_at": t1.isoformat(),
                        "notification_muted": True,
                        "user_hidden_from_timeline": True,
                        "done": True,
                        "last_read_at": t1.isoformat(),
                        "last_user_input_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["updated"] is True

                # read_through_rejected when last_read_at > last_console_result_at
                py_r, rs_r = await call_both(
                    "session.preferences.update.v2",
                    {
                        "session_id": s1,
                        "owner_id": owner_id,
                        "observed_at": t2.isoformat(),
                        "last_read_at": t2.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r.get("read_through_rejected") is True

                # 2. directed_input.create.v2 (same-session invalid, create, replay, conflict, reply)
                await assert_both_error(
                    "directed_input.create.v2",
                    {
                        "owner_id": owner_id,
                        "source_session_id": s1,
                        "target_session_id": s1,
                        "text": "self",
                        "reply_to_id": None,
                        "client_request_id": "cr-self",
                        "created_at": t1.isoformat(),
                    },
                    "invalid_request",
                )

                py_r, rs_r = await call_both(
                    "directed_input.create.v2",
                    {
                        "owner_id": owner_id,
                        "source_session_id": s1,
                        "target_session_id": s2,
                        "text": "please check",
                        "reply_to_id": None,
                        "client_request_id": "cr-1",
                        "created_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["created"] is True
                di_id = rs_r["directed_input"]["id"]

                # Exact replay
                py_r, rs_r = await call_both(
                    "directed_input.create.v2",
                    {
                        "owner_id": owner_id,
                        "source_session_id": s1,
                        "target_session_id": s2,
                        "text": "please check",
                        "reply_to_id": None,
                        "client_request_id": "cr-1",
                        "created_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r
                assert rs_r["created"] is False

                # Idempotency conflict
                await assert_both_error(
                    "directed_input.create.v2",
                    {
                        "owner_id": owner_id,
                        "source_session_id": s1,
                        "target_session_id": s2,
                        "text": "different text",
                        "reply_to_id": None,
                        "client_request_id": "cr-1",
                        "created_at": t1.isoformat(),
                    },
                    "conflict",
                )

                # 3. directed_input.link_receipt.v2 (link, replay, conflict)
                py_r, rs_r = await call_both(
                    "directed_input.link_receipt.v2",
                    {
                        "owner_id": owner_id,
                        "directed_input_id": di_id,
                        "input_receipt_id": rec1,
                        "observed_at": t1.isoformat(),
                    },
                )
                assert rs_r == py_r

                await assert_both_error(
                    "directed_input.link_receipt.v2",
                    {
                        "owner_id": owner_id,
                        "directed_input_id": di_id,
                        "input_receipt_id": rec2,
                        "observed_at": t1.isoformat(),
                    },
                    "conflict",
                )

                # 4. directed_input.list.v2 & directed_input.read.v2
                py_r, rs_r = await call_both(
                    "directed_input.list.v2",
                    {
                        "owner_id": owner_id,
                        "session_id": s2,
                        "direction": "inbound",
                        "after_id": 0,
                        "limit": 10,
                    },
                )
                assert rs_r == py_r
                assert len(rs_r["directed_inputs"]) == 1

                py_r, rs_r = await call_both(
                    "directed_input.read.v2",
                    {"owner_id": owner_id, "directed_input_id": di_id},
                )
                assert rs_r == py_r
                assert rs_r["directed_input"]["input_receipt"]["id"] == rec1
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_title_complete_fail_parity(tmp_path: Path):
    from sqlalchemy import text

    base_db = tmp_path / "base_title.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    t0 = datetime(2026, 6, 1, 12, 0, 0, tzinfo=UTC)
    s_norm = str(uuid4())
    s_inelig = str(uuid4())
    s_fail = str(uuid4())
    s_prov_fail = str(uuid4())
    s_missing = str(uuid4())

    ts_str = t0.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    with engine.begin() as conn:
        for sid, cwd, prov in [
            (s_norm, "/Users/dev/app", "claude"),
            (s_inelig, "/tmp/demo/evidence/raw/x", "claude"),
            (s_fail, "/Users/dev/app", "codex"),
            (s_prov_fail, "/Users/dev/app", "codex"),
        ]:
            conn.execute(
                text(
                    "INSERT INTO sessions (session_id, tenant_id, machine_id, provider, cwd, "
                    "started_at, ended_at, last_activity_at, "
                    "commit_seq, created_at, updated_at) "
                    "VALUES (:sid, 't1', 'm1', :prov, :cwd, :ts, :ts, :ts, 1, :ts, :ts)"
                ),
                {"sid": sid, "prov": prov, "cwd": cwd, "ts": ts_str},
            )
            conn.execute(
                text(
                    "INSERT INTO live_session_catalog (session_id, provider, environment, started_at, updated_at) "
                    "VALUES (:sid, :prov, 'mac', :ts, :ts)"
                ),
                {"sid": sid, "prov": prov, "ts": ts_str},
            )
            conn.execute(
                text(
                    "INSERT INTO live_timeline_cards (session_id, provider, environment, started_at, "
                    "last_activity_at, parser_revision, updated_at) "
                    "VALUES (:sid, :prov, 'mac', :ts, :ts, 'v1', :ts)"
                ),
                {"sid": sid, "prov": prov, "ts": ts_str},
            )
    engine.dispose()

    py_db = tmp_path / "py_title.db"
    rs_db = tmp_path / "rs_title.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_title.sock"
    rs_sock = tmp_path / "rs_title.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-title-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-title-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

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

                t1 = datetime(2026, 6, 1, 13, 0, 0, tzinfo=UTC)

                # Path-like title rejected (Python raises unhandled ValueError -> internal; Rust rejects cleanly as invalid_request)
                with pytest.raises(CatalogRemoteError):
                    await py_client.call(
                        "storage.session.title.complete.v2",
                        {"session_id": s_norm, "title": "/Users/david/project", "completed_at": t1.isoformat()},
                    )
                with pytest.raises(CatalogRemoteError) as rs_exc:
                    await rs_client.call(
                        "storage.session.title.complete.v2",
                        {"session_id": s_norm, "title": "/Users/david/project", "completed_at": t1.isoformat()},
                    )
                assert rs_exc.value.code == "invalid_request"

                # Missing session
                py_r, rs_r = await call_both(
                    "storage.session.title.complete.v2",
                    {"session_id": s_missing, "title": "Fix bug", "completed_at": t1.isoformat()},
                )
                assert rs_r == py_r
                assert rs_r["missing"] is True

                # Provider anchor -> AI promotion -> AI no-op -> user override
                py_r, rs_r = await call_both(
                    "storage.session.title.complete.v2",
                    {"session_id": s_norm, "title": "Initial provider title", "completed_at": t1.isoformat(), "source": "provider"},
                )
                assert rs_r == py_r and rs_r["changed"] is True

                py_r, rs_r = await call_both(
                    "storage.session.title.complete.v2",
                    {"session_id": s_norm, "title": "Refined AI title", "completed_at": t1.isoformat(), "source": "ai"},
                )
                assert rs_r == py_r and rs_r["changed"] is True

                py_r, rs_r = await call_both(
                    "storage.session.title.complete.v2",
                    {"session_id": s_norm, "title": "Second AI attempt", "completed_at": t1.isoformat()},
                )
                assert rs_r == py_r and rs_r["changed"] is False and rs_r["title"] == "Refined AI title"

                py_r, rs_r = await call_both(
                    "storage.session.title.complete.v2",
                    {"session_id": s_norm, "title": "User custom title", "completed_at": t1.isoformat(), "source": "user"},
                )
                assert rs_r == py_r and rs_r["changed"] is True and rs_r["title"] == "User custom title"

                # Ineligible session: AI rejected, user allowed
                py_r, rs_r = await call_both(
                    "storage.session.title.complete.v2",
                    {"session_id": s_inelig, "title": "AI title", "completed_at": t1.isoformat()},
                )
                assert rs_r == py_r and rs_r["ineligible"] is True

                py_r, rs_r = await call_both(
                    "storage.session.title.complete.v2",
                    {"session_id": s_inelig, "title": "Manual title", "completed_at": t1.isoformat(), "source": "user"},
                )
                assert rs_r == py_r and rs_r["changed"] is True

                # Fail title: missing session, retryable failure, terminal failure (unanchored + provider-anchored)
                py_r, rs_r = await call_both(
                    "storage.session.title.fail.v2",
                    {"session_id": s_missing, "reason": "llm_error", "failed_at": t1.isoformat()},
                )
                assert rs_r == py_r and rs_r["changed"] is False

                for _ in range(5):
                    py_r, rs_r = await call_both(
                        "storage.session.title.fail.v2",
                        {"session_id": s_fail, "reason": "empty_title", "failed_at": t1.isoformat()},
                    )
                    assert rs_r == py_r
                assert rs_r["terminal"] is True

                # Provider-anchored terminal failure keeps anchor
                py_r, rs_r = await call_both(
                    "storage.session.title.complete.v2",
                    {"session_id": s_prov_fail, "title": "Provider fallback", "completed_at": t1.isoformat(), "source": "provider"},
                )
                assert rs_r == py_r
                for _ in range(5):
                    py_r, rs_r = await call_both(
                        "storage.session.title.fail.v2",
                        {"session_id": s_prov_fail, "reason": "empty_title", "failed_at": t1.isoformat()},
                    )
                    assert rs_r == py_r
                assert rs_r["terminal"] is True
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_title_dependency_funnel_models_parity(tmp_path: Path):
    from sqlalchemy import text

    base_db = tmp_path / "base_w7a.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    t0 = datetime(2026, 6, 1, 12, 0, 0, tzinfo=UTC)
    ts_str = t0.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    s1 = str(uuid4())
    s_hidden = str(uuid4())
    s_other_dev = str(uuid4())

    with engine.begin() as conn:
        conn.execute(
            text("INSERT INTO users (id, email, is_active, role, created_at) VALUES (7, 'owner@example.com', 1, 'admin', :ts)"),
            {"ts": ts_str},
        )
        conn.execute(
            text(
                "INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) "
                "VALUES ('tok-1', 7, 'dev-a', 'h1', :ts), ('tok-2', 7, 'dev-b', 'h2', :ts)"
            ),
            {"ts": ts_str},
        )
        for sid, prov, dev, hidden in [
            (s1, "claude", "dev-a", 0),
            (s_hidden, "claude", "dev-a", 1),
            (s_other_dev, "codex", "dev-b", 0),
        ]:
            conn.execute(
                text(
                    "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, "
                    "environment, cwd, user_messages, first_user_message_preview, "
                    "semantic_projection_version, hidden_from_default_timeline, "
                    "started_at, ended_at, last_activity_at, commit_seq, created_at, updated_at) "
                    "VALUES (:sid, 't1', '7', :dev, :prov, 'mac', '/Users/dev/app', 2, 'fix bug', "
                    "1, :hid, :ts, :ts, :ts, 1, :ts, :ts)"
                ),
                {"sid": sid, "prov": prov, "dev": dev, "hid": hidden, "ts": ts_str},
            )
            conn.execute(
                text(
                    "INSERT INTO live_session_catalog (session_id, provider, environment, device_id, "
                    "started_at, last_activity_at, updated_at) "
                    "VALUES (:sid, :prov, 'mac', :dev, :ts, :ts, :ts)"
                ),
                {"sid": sid, "prov": prov, "dev": dev, "ts": ts_str},
            )
        conn.execute(
            text(
                "INSERT INTO session_provider_facts (session_id, kind, at, source_epoch, source_position, payload_json, commit_seq, created_at) "
                "VALUES (:s1, 'step.usage', :ts, 'ep-1', 1, '{\"model\":\"claude-sonnet-4\"}', 1, :ts), "
                "(:s2, 'step.usage', :ts, 'ep-2', 1, '{\"model\":\"gpt-5.3-codex\"}', 1, :ts)"
            ),
            {"s1": s1, "s2": s_other_dev, "ts": ts_str},
        )
    engine.dispose()

    py_db = tmp_path / "py_w7a.db"
    rs_db = tmp_path / "rs_w7a.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w7a.sock"
    rs_sock = tmp_path / "rs_w7a.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w7a-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w7a-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def strip_dynamic(obj):
                    if isinstance(obj, dict):
                        return {
                            k: strip_dynamic(v)
                            for k, v in obj.items()
                            if k not in ("observed_at", "incident_id", "oldest_pending_age_seconds", "oldest_overdue_age_seconds")
                        }
                    if isinstance(obj, list):
                        return [strip_dynamic(x) for x in obj]
                    return obj

                ident = {
                    "provider": "openai",
                    "model": "gpt-4.1-mini",
                    "credential_binding": "default",
                    "credential_generation": "gen-1",
                }
                t1 = datetime(2026, 6, 1, 13, 0, 0, tzinfo=UTC)
                t2 = datetime(2026, 6, 1, 13, 0, 10, tzinfo=UTC)
                t3 = datetime(2026, 6, 1, 13, 2, 0, tzinfo=UTC)
                t4 = datetime(2026, 6, 1, 13, 2, 5, tzinfo=UTC)
                p_tok1 = str(uuid4())
                p_tok2 = str(uuid4())

                # 1. reconcile
                py_r, rs_r = await call_both(
                    "storage.session.title.dependency.reconcile.v2",
                    {**ident, "observed_at": t1.isoformat()},
                )
                assert rs_r == py_r and rs_r["changed"] is True

                # 2. acquire while healthy -> allowed, probe=False
                py_r, rs_r = await call_both(
                    "storage.session.title.dependency.acquire.v2",
                    {**ident, "session_id": s1, "probe_token": p_tok1, "observed_at": t1.isoformat(), "lease_seconds": 30},
                )
                assert rs_r == py_r and rs_r["allowed"] is True and rs_r["probe"] is False

                # 3. fail -> opens incident
                py_r, rs_r = await call_both(
                    "storage.session.title.dependency.fail.v2",
                    {
                        **ident,
                        "session_id": s1,
                        "probe_token": p_tok1,
                        "failure_class": "availability",
                        "reason": "503 upstream",
                        "failed_at": t1.isoformat(),
                    },
                )
                assert strip_dynamic(rs_r) == strip_dynamic(py_r)
                assert rs_r["new_incident"] is True
                py_inc = py_r["incident_id"]
                rs_inc = rs_r["incident_id"]

                # 4. health check while degraded
                py_r, rs_r = await call_both("storage.session.title.dependency.health.v2", {})
                assert strip_dynamic(rs_r) == strip_dynamic(py_r)
                assert rs_r["status"] == "degraded" and rs_r["open_dependencies"] == 1

                # 5. acquire probe after probe_due -> allowed, probe=True
                py_r, rs_r = await call_both(
                    "storage.session.title.dependency.acquire.v2",
                    {**ident, "session_id": s1, "probe_token": p_tok2, "observed_at": t3.isoformat(), "lease_seconds": 30},
                )
                assert strip_dynamic(rs_r) == strip_dynamic(py_r)
                assert rs_r["allowed"] is True and rs_r["probe"] is True

                # 6. recover with matching incident_id + probe_token
                py_rec = await py_client.call(
                    "storage.session.title.dependency.recover.v2",
                    {**ident, "incident_id": py_inc, "probe_token": p_tok2, "recovered_at": t4.isoformat()},
                )
                rs_rec = await rs_client.call(
                    "storage.session.title.dependency.recover.v2",
                    {**ident, "incident_id": rs_inc, "probe_token": p_tok2, "recovered_at": t4.isoformat()},
                )
                assert strip_dynamic(rs_rec) == strip_dynamic(py_rec)
                assert rs_rec["changed"] is True and rs_rec["rearmed_sessions"] == 1

                # 7. tenant.funnel.facts.read.v2 (excludes hidden_from_default_timeline)
                py_r, rs_r = await call_both("tenant.funnel.facts.read.v2", {"owner_id": "7"})
                assert strip_dynamic(rs_r) == strip_dynamic(py_r)
                assert len(rs_r["providers"]) == 2

                # 8. machine.models.list.v2
                py_r, rs_r = await call_both(
                    "machine.models.list.v2",
                    {"owner_id": 7, "device_id": "dev-a", "limit": 10},
                )
                assert strip_dynamic(rs_r) == strip_dynamic(py_r)
                assert "claude" in rs_r["providers"] and "codex" in rs_r["providers"]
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_ops_admin_backup_parity(tmp_path: Path):
    from sqlalchemy import text
    from zerg.catalogd.backup import verify_restore_point

    base_db = tmp_path / "base_w7b.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    t0 = datetime(2026, 6, 1, 12, 0, 0, tzinfo=UTC)
    ts_str = t0.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    s1 = str(uuid4())
    s_parent = str(uuid4())
    op_id = str(uuid4())

    with engine.begin() as conn:
        conn.execute(
            text("INSERT INTO users (id, email, is_active, role, created_at) VALUES (9, 'ops@example.com', 1, 'admin', :ts)"),
            {"ts": ts_str},
        )
        conn.execute(
            text("INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES ('tok-9', 9, 'dev-auto', 'h9', :ts)"),
            {"ts": ts_str},
        )
        for sid in (s1, s_parent):
            conn.execute(
                text(
                    "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, "
                    "environment, cwd, started_at, ended_at, last_activity_at, commit_seq, created_at, updated_at) "
                    "VALUES (:sid, 't1', '9', 'dev-auto', 'claude', 'mac', '/Users/dev/app', :ts, :ts, :ts, 1, :ts, :ts)"
                ),
                {"sid": sid, "ts": ts_str},
            )
            conn.execute(
                text(
                    "INSERT INTO live_session_catalog (session_id, provider, environment, device_id, started_at, updated_at) "
                    "VALUES (:sid, 'claude', 'mac', 'dev-auto', :ts, :ts)"
                ),
                {"sid": sid, "ts": ts_str},
            )
            conn.execute(
                text(
                    "INSERT INTO live_timeline_cards (session_id, provider, environment, started_at, "
                    "last_activity_at, parser_revision, updated_at) "
                    "VALUES (:sid, 'claude', 'mac', :ts, :ts, 'v1', :ts)"
                ),
                {"sid": sid, "ts": ts_str},
            )
        conn.execute(
            text(
                "INSERT INTO live_machine_control_operations (id, owner_id, session_id, device_id, provider, "
                "command_type, command_id, status, request_json, timeout_secs, started_at, created_at, updated_at) "
                "VALUES (:oid, 9, :sid, 'dev-auto', 'claude', 'interrupt', 'cmd-1', 'running', '{}', 30, :ts, :ts, :ts)"
            ),
            {"oid": op_id, "sid": s1, "ts": ts_str},
        )
    engine.dispose()

    py_db = tmp_path / "py_w7b.db"
    rs_db = tmp_path / "rs_w7b.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w7b.sock"
    rs_sock = tmp_path / "rs_w7b.sock"
    data_root = tmp_path / "data_root"
    data_root.mkdir()
    py_backup_dir = tmp_path / "py_backup"
    rs_backup_dir = tmp_path / "rs_backup"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w7b-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w7b-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                t1 = datetime(2026, 6, 1, 13, 0, 0, tzinfo=UTC)

                # 1. catalogd.device.automation.set.v2
                py_r, rs_r = await call_both(
                    "catalogd.device.automation.set.v2",
                    {"owner_id": 9, "device_id": "dev-auto", "automation": True, "observed_at": t1.isoformat()},
                )
                assert set(rs_r["reclassified"]) == set(py_r["reclassified"])
                assert rs_r["found"] == py_r["found"] is True
                assert rs_r["tokens_updated"] == py_r["tokens_updated"] == 1
                assert rs_r["commit_seq"] == py_r["commit_seq"]

                # 2. catalogd.session.reclassify_origin.v2 (with parent lineage)
                py_r, rs_r = await call_both(
                    "catalogd.session.reclassify_origin.v2",
                    {
                        "session_id": s1,
                        "origin_kind": "hatch_automation",
                        "observed_at": t1.isoformat(),
                        "subagent_parent_session_id": s_parent,
                        "subagent_run_id": "hatch-run-1",
                    },
                )
                assert rs_r == py_r and rs_r["reclassified"] is True and rs_r["changed"] is True

                # Idempotent replay -> changed=False
                py_r, rs_r = await call_both(
                    "catalogd.session.reclassify_origin.v2",
                    {
                        "session_id": s1,
                        "origin_kind": "hatch_automation",
                        "observed_at": t1.isoformat(),
                        "subagent_parent_session_id": s_parent,
                        "subagent_run_id": "hatch-run-1",
                    },
                )
                assert rs_r == py_r and rs_r["changed"] is False

                # 3. catalogd.session.reconcile_visibility.v2
                py_r, rs_r = await call_both(
                    "catalogd.session.reconcile_visibility.v2",
                    {"session_id": s1, "system_hidden": False, "observed_at": t1.isoformat()},
                )
                assert rs_r == py_r and rs_r["found"] is True and rs_r["rows_changed"] > 0

                # 4. control.operation.finish.v2 (finish, then idempotent replay)
                py_r, rs_r = await call_both(
                    "control.operation.finish.v2",
                    {"operation_id": op_id, "status": "succeeded", "result": {"ok": True}, "error": None},
                )
                assert rs_r == py_r and rs_r["found"] is True and rs_r["changed"] is True

                py_r, rs_r = await call_both(
                    "control.operation.finish.v2",
                    {"operation_id": op_id, "status": "failed", "result": None, "error": {"code": "late"}},
                )
                assert rs_r == py_r and rs_r["found"] is True and rs_r["changed"] is False

                # 5. backup.snapshot.create.v2 (cross-verified by Python verify_restore_point!)
                py_b = await py_client.call(
                    "backup.snapshot.create.v2",
                    {"output_dir": str(py_backup_dir), "data_root": str(data_root)},
                )
                rs_b = await rs_client.call(
                    "backup.snapshot.create.v2",
                    {"output_dir": str(rs_backup_dir), "data_root": str(data_root)},
                )
                assert rs_b["schema_version"] == py_b["schema_version"]
                assert rs_b["commit_seq"] == py_b["commit_seq"]
                assert rs_b["object_count"] == py_b["object_count"] == 0
                assert rs_b["object_set_sha256"] == py_b["object_set_sha256"]
                verified = verify_restore_point(manifest_path=Path(rs_b["manifest_path"]), data_root=data_root)
                assert verified["catalog_sha256"] == rs_b["catalog_sha256"]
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_inputs_attachments_parity(tmp_path: Path):
    from sqlalchemy import text

    base_db = tmp_path / "base_w7c.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    t0 = datetime(2026, 6, 1, 12, 0, 0, tzinfo=UTC)
    ts_str = t0.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    s1 = str(uuid4())
    r_queued = str(uuid4())
    r_steer = str(uuid4())
    att_id = str(uuid4())

    with engine.begin() as conn:
        conn.execute(
            text(
                "INSERT INTO live_session_input_receipts (id, owner_id, session_id, provider, text, "
                "intent, status, client_request_id, origin, delivery_request_id, created_at, updated_at) "
                "VALUES (:r1, 5, :sid, 'claude', 'hello', 'send', 'queued', 'cr-q', 'user', NULL, :ts, :ts), "
                "(:r2, 5, :sid, 'claude', 'steer msg', 'steer', 'delivering', 'cr-s', 'user', 'dr-1', :ts, :ts)"
            ),
            {"r1": r_queued, "r2": r_steer, "sid": s1, "ts": ts_str},
        )
    engine.dispose()

    py_db = tmp_path / "py_w7c.db"
    rs_db = tmp_path / "rs_w7c.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w7c.sock"
    rs_sock = tmp_path / "rs_w7c.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w7c-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w7c-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def strip_ts(obj):
                    if isinstance(obj, dict):
                        return {k: strip_ts(v) for k, v in obj.items() if k not in ("created_at", "updated_at")}
                    if isinstance(obj, list):
                        return [strip_ts(x) for x in obj]
                    return obj

                exp = datetime(2030, 1, 1, 0, 0, 0, tzinfo=UTC)
                att_payload = {
                    "id": att_id,
                    "input_receipt_id": r_queued,
                    "owner_id": 5,
                    "session_id": s1,
                    "mime_type": "image/png",
                    "byte_size": 1024,
                    "sha256": "a" * 64,
                    "blob_path": "attachments/test.png",
                    "original_filename": "screen.png",
                    "original_byte_size": 2048,
                    "expires_at": exp.isoformat(),
                }

                # 1. attachment.create (create + idempotent replay)
                py_r, rs_r = await call_both(
                    "session.input.attachment.create.v2",
                    {"allow_unbound": False, "attachment": att_payload},
                )
                assert strip_ts(rs_r) == strip_ts(py_r) and rs_r["created"] is True

                # Note: Python has a naive-vs-aware expires_at bug on replay; Rust compares UTC instants cleanly.
                rs_replay = await rs_client.call(
                    "session.input.attachment.create.v2",
                    {"allow_unbound": False, "attachment": att_payload},
                )
                assert rs_replay["created"] is False and rs_replay["attachment"]["id"] == att_id

                # 2. attachment.list & attachment.read
                py_r, rs_r = await call_both(
                    "session.input.attachment.list.v2",
                    {"owner_id": 5, "session_id": s1, "input_receipt_id": r_queued},
                )
                assert strip_ts(rs_r) == strip_ts(py_r) and len(rs_r["attachments"]) == 1

                py_r, rs_r = await call_both(
                    "session.input.attachment.read.v2",
                    {"owner_id": 5, "session_id": s1, "input_receipt_id": r_queued, "attachment_id": att_id},
                )
                assert strip_ts(rs_r) == strip_ts(py_r) and rs_r["found"] is True

                # 3. receipts.list & export.list
                py_r, rs_r = await call_both("session.input.receipts.list.v2", {"session_id": s1})
                assert strip_ts(rs_r) == strip_ts(py_r) and len(rs_r["receipts"]) == 2

                py_r, rs_r = await call_both(
                    "session.input.export.list.v2",
                    {"owner_id": 5, "session_id": s1, "after": None, "limit": 10},
                )
                assert strip_ts(rs_r) == strip_ts(py_r) and len(rs_r["receipts"]) == 2 and rs_r["has_more"] is False

                # 4. attachment.delete
                py_r, rs_r = await call_both(
                    "session.input.attachment.delete.v2",
                    {"owner_id": 5, "session_id": s1, "input_receipt_id": r_queued},
                )
                assert rs_r == py_r and rs_r["deleted"] == 1

                # 5. cancel queued receipt
                py_r, rs_r = await call_both(
                    "session.input.cancel.v2",
                    {"session_id": s1, "receipt_id": r_queued},
                )
                assert strip_ts(rs_r) == strip_ts(py_r) and rs_r["cancelled"] is True

                # 6. withdraw refused steer receipt
                py_r, rs_r = await call_both(
                    "session.input.steer.withdraw.v2",
                    {"session_id": s1, "receipt_id": r_steer, "delivery_request_id": "dr-1"},
                )
                assert rs_r == py_r and rs_r["withdrawn"] is True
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_storage_maint_parity(tmp_path: Path):
    from sqlalchemy import text

    base_db = tmp_path / "base_w8a.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    t0 = datetime(2026, 5, 1, 10, 0, 0, tzinfo=UTC)
    t1 = datetime(2026, 6, 1, 12, 0, 0, tzinfo=UTC)
    t_old = datetime(2026, 4, 1, 12, 0, 0, tzinfo=UTC)
    ts0 = t0.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    ts1 = t1.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    ts_old = t_old.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")

    run_id = str(uuid4())
    s_cur = str(uuid4())
    s_leg = str(uuid4())
    s_twin = str(uuid4())
    gen_leg = str(uuid4())
    gen_twin = str(uuid4())
    obj_retired = str(uuid4())
    env_leg = "1" * 64
    env_twin = "2" * 64

    with engine.begin() as conn:
        conn.execute(
            text(
                "INSERT INTO legacy_migration_runs (run_id, legacy_high_watermark, expected_session_count, "
                "state, commit_seq, created_at, updated_at) "
                "VALUES (:rid, 500, 2, 'running', 1, :ts, :ts)"
            ),
            {"rid": run_id, "ts": ts1},
        )
        conn.execute(
            text(
                "INSERT INTO legacy_migration_sessions (run_id, session_id, state, source_expected, "
                "source_covered, source_missing, media_expected, media_covered, media_missing, "
                "commit_seq, created_at, updated_at) "
                "VALUES (:rid, :s1, 'verified', 3, 3, 0, 1, 1, 0, 1, :ts, :ts), "
                "(:rid, :s2, 'pending', 2, 0, 2, 0, 0, 0, 1, :ts, :ts)"
            ),
            {"rid": run_id, "s1": s_cur, "s2": s_leg, "ts": ts1},
        )
        # Cursor session for activity repair
        conn.execute(
            text(
                "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, environment, "
                "started_at, ended_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:sid, 't1', '1', 'm1', 'cursor', 'mac', :ts1, :ts1, :ts1, 1, :ts1, :ts1)"
            ),
            {"sid": s_cur, "ts1": ts1},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_catalog (session_id, provider, environment, started_at, last_activity_at, updated_at) "
                "VALUES (:sid, 'cursor', 'mac', :ts1, :ts1, :ts1)"
            ),
            {"sid": s_cur, "ts1": ts1},
        )
        # Legacy + native twin pair + retired render object
        for sid, gen_id, rstate in [(s_leg, gen_leg, "ready"), (s_twin, gen_twin, "ready")]:
            conn.execute(
                text(
                    "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, environment, "
                    "provider_session_id, render_state, current_render_generation, "
                    "started_at, ended_at, last_activity_at, commit_seq, created_at, updated_at) "
                    "VALUES (:sid, 't1', '1', 'm1', 'claude', 'mac', 'ps-1', :rs, :gid, :ts1, :ts1, :ts1, 1, :ts1, :ts1)"
                ),
                {"sid": sid, "rs": rstate, "gid": gen_id, "ts1": ts1},
            )
            conn.execute(
                text(
                    "INSERT INTO render_generations (generation_id, session_id, parser_revision, ordering_revision, "
                    "source_chain_hash, state, object_count, event_count, commit_seq, created_at, updated_at) "
                    "VALUES (:gid, :sid, 'p1', 'o1', :h, 'current', 1, 1, 1, :ts1, :ts1)"
                ),
                {"gid": gen_id, "sid": sid, "h": "d" * 64, "ts1": ts1},
            )
        conn.execute(
            text(
                "INSERT INTO raw_objects (envelope_id, tenant_id, machine_id, provider, opaque_source_id, "
                "source_epoch, range_kind, range_start, range_end, record_count, record_hashes_hash, "
                "session_id, provenance_kind, render_state, object_path, object_hash, payload_hash, compressed_hash, "
                "compressed_size, uncompressed_size, commit_seq, sealed_at, created_at) "
                "VALUES (:e1, 't1', 'm1', 'claude', 'src-1', 'ep-1', 'byte_offset', 0, 10, 1, :h1, :s1, 'legacy_jsonl', 'ready', 'raw/1', :h1, :h1, :h1, 10, 20, 1, :ts1, :ts1), "
                "(:e2, 't1', 'm1', 'claude', 'src-2', 'ep-2', 'byte_offset', 0, 10, 1, :h2, :s2, 'native', 'ready', 'raw/2', :h2, :h2, :h2, 10, 20, 1, :ts1, :ts1)"
            ),
            {"e1": env_leg, "e2": env_twin, "h1": "a" * 64, "h2": "b" * 64, "s1": s_leg, "s2": s_twin, "ts1": ts1},
        )
        conn.execute(
            text(
                "INSERT INTO render_objects (object_id, session_id, generation_id, source_envelope_id, "
                "object_path, object_hash, payload_hash, compressed_size, "
                "uncompressed_size, event_count, commit_seq, retired_at, retirement_revision, created_at) "
                "VALUES (:oid, :sid, :gid, :env, 'render/old', :h, :h, 50, 100, 1, 1, :ts_old, 2, :ts_old)"
            ),
            {"oid": obj_retired, "sid": s_twin, "gid": str(uuid4()), "env": env_twin, "h": "c" * 64, "ts_old": ts_old},
        )
    engine.dispose()

    py_db = tmp_path / "py_w8a.db"
    rs_db = tmp_path / "rs_w8a.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8a.sock"
    rs_sock = tmp_path / "rs_w8a.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8a-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8a-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                # 1. migration.run.summary.v2
                py_r, rs_r = await call_both("migration.run.summary.v2", {"run_id": run_id})
                assert rs_r == py_r and rs_r["summary"]["registered_session_count"] == 2

                # 2. storage.cursor.activity.repair.v2 (dry_run then apply)
                t_now = datetime(2026, 6, 2, 0, 0, 0, tzinfo=UTC)
                py_r, rs_r = await call_both(
                    "storage.cursor.activity.repair.v2",
                    {
                        "session_id": s_cur,
                        "expected_started_at": t1.isoformat(),
                        "source_started_at": t0.isoformat(),
                        "expected_last_activity_at": t1.isoformat(),
                        "source_last_activity_at": t0.isoformat(),
                        "now": t_now.isoformat(),
                        "dry_run": True,
                    },
                )
                assert rs_r == py_r and rs_r["dry_run"] is True and rs_r["repaired"] is False

                py_r, rs_r = await call_both(
                    "storage.cursor.activity.repair.v2",
                    {
                        "session_id": s_cur,
                        "expected_started_at": t1.isoformat(),
                        "source_started_at": t0.isoformat(),
                        "expected_last_activity_at": t1.isoformat(),
                        "source_last_activity_at": t0.isoformat(),
                        "now": t_now.isoformat(),
                        "dry_run": False,
                    },
                )
                assert rs_r == py_r and rs_r["repaired"] is True

                # 3. storage.render.retired.reclaim.v2
                py_r, rs_r = await call_both(
                    "storage.render.retired.reclaim.v2",
                    {
                        "retired_before": t1.isoformat(),
                        "limit": 100,
                        "after_revision": None,
                        "after_rowid": None,
                    },
                )
                assert rs_r == py_r and rs_r["deleted_rows"] == 1

                # 4. storage.session.legacy_twin.retire.v2
                py_r, rs_r = await call_both(
                    "storage.session.legacy_twin.retire.v2",
                    {
                        "session_id": s_leg,
                        "twin_session_id": s_twin,
                        "window_seconds": 60,
                        "observed_at": t_now.isoformat(),
                    },
                )
                assert rs_r == py_r and rs_r["changed"] is True

                # 5. storage.session.relinked_legacy.reconcile.v2 (conflict check)
                with pytest.raises(CatalogRemoteError) as py_exc:
                    await py_client.call(
                        "storage.session.relinked_legacy.reconcile.v2",
                        {"session_id": s_twin, "observed_at": t_now.isoformat()},
                    )
                with pytest.raises(CatalogRemoteError) as rs_exc:
                    await rs_client.call(
                        "storage.session.relinked_legacy.reconcile.v2",
                        {"session_id": s_twin, "observed_at": t_now.isoformat()},
                    )
                assert py_exc.value.code == rs_exc.value.code == "conflict"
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_inputs_lifecycle_parity(tmp_path: Path):
    import json as _json
    from datetime import timedelta
    from sqlalchemy import text
    from zerg.services.session_input_links import input_event_id

    base_db = tmp_path / "base_w8c.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    now = datetime.now(UTC)
    t_old = (now - timedelta(minutes=10)).replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    t_now_str = (now - timedelta(seconds=5)).replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    t_future_str = (now + timedelta(hours=1)).replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    s1 = str(uuid4())
    th1 = str(uuid4())
    th2 = str(uuid4())
    r_stale = str(uuid4())
    r_starting = str(uuid4())
    r_deliv = str(uuid4())
    r_requeue = str(uuid4())
    r_id_link = str(uuid4())
    r_text_link = str(uuid4())
    r_tie1 = str(uuid4())
    r_tie2 = str(uuid4())
    turn_starting = str(uuid4())
    turn_id_link = str(uuid4())
    att_id = str(uuid4())

    with engine.begin() as conn:
        conn.execute(
            text(
                "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, "
                "environment, cwd, started_at, ended_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:sid, 't1', '5', 'dev-1', 'claude', 'mac', '/app', :ts, :ts, :ts, 1, :ts, :ts)"
            ),
            {"sid": s1, "ts": t_now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_input_receipts "
                "(id, owner_id, session_id, provider, text, intent, status, client_request_id, origin, "
                "delivery_request_id, delivery_attempts, error_json, created_at, updated_at) VALUES "
                "(:r_stale, 5, :sid, 'claude', 'stale msg', 'send', 'delivering', 'cr-stale', 'user', 'dr-stale', 0, NULL, :old, :old), "
                "(:r_start, 5, :sid, 'claude', 'starting msg', 'send', 'delivering', 'cr-start', 'user', 'dr-start', 0, NULL, :old, :old), "
                "(:r_deliv, 5, :sid, 'claude', 'deliver me', 'send', 'delivering', 'cr-deliv', 'user', 'dr-deliv', 0, NULL, :now, :now), "
                "(:r_req, 5, :sid, 'claude', 'requeue me', 'send', 'delivering', 'cr-req', 'user', 'dr-req', 0, NULL, :now, :now), "
                "(:r_idl, 5, :sid, 'claude', 'identity msg', 'send', 'delivered', 'cr-idl', 'user', 'dr-idl', 0, NULL, :now, :now), "
                "(:r_txt, 5, :sid, 'claude', 'unique text prompt', 'send', 'delivered', 'cr-txt', 'user', 'dr-txt', 0, NULL, :now, :now), "
                "(:r_tie1, 5, :sid, 'claude', 'dup text', 'send', 'delivered', 'cr-tie1', 'user', 'dr-t1', 0, NULL, :now, :now), "
                "(:r_tie2, 5, :sid, 'claude', 'dup text', 'send', 'delivered', 'cr-tie2', 'user', 'dr-t2', 0, NULL, :now, :now)"
            ),
            {
                "r_stale": r_stale,
                "r_start": r_starting,
                "r_deliv": r_deliv,
                "r_req": r_requeue,
                "r_idl": r_id_link,
                "r_txt": r_text_link,
                "r_tie1": r_tie1,
                "r_tie2": r_tie2,
                "sid": s1,
                "old": t_old,
                "now": t_now_str,
            },
        )
        conn.execute(
            text(
                "INSERT INTO live_console_turns "
                "(id, session_id, thread_id, receipt_id, state, provider, device_id, cwd, created_at, updated_at) VALUES "
                "(:t1, :sid, :th1, :r_start, 'starting', 'claude', 'dev-1', '/app', :now, :now), "
                "(:t2, :sid, :th2, :r_idl, 'active', 'claude', 'dev-1', '/app', :now, :now)"
            ),
            {
                "t1": turn_starting,
                "t2": turn_id_link,
                "sid": s1,
                "th1": th1,
                "th2": th2,
                "r_start": r_starting,
                "r_idl": r_id_link,
                "now": t_now_str,
            },
        )
        conn.execute(
            text(
                "INSERT INTO live_session_input_attachments "
                "(id, input_receipt_id, owner_id, session_id, mime_type, byte_size, sha256, blob_path, "
                "original_filename, original_byte_size, created_at, expires_at) "
                "VALUES (:aid, :r_idl, 5, :sid, 'image/png', 123, :sha, 'a/b.png', 'shot.png', 123, :now, :fut)"
            ),
            {"aid": att_id, "r_idl": r_id_link, "sid": s1, "sha": "a" * 64, "now": t_now_str, "fut": t_future_str},
        )
    engine.dispose()

    py_db = tmp_path / "py_w8c.db"
    rs_db = tmp_path / "rs_w8c.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8c.sock"
    rs_sock = tmp_path / "rs_w8c.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8c-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8c-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def norm_receipt(r: dict | None) -> dict | None:
                    if r is None:
                        return None
                    out = dict(r)
                    out.pop("id", None)
                    out.pop("created_at", None)
                    out.pop("updated_at", None)
                    if out.get("error_json"):
                        out["error_json"] = _json.loads(out["error_json"])
                    return out

                # 1. session.input.sweep_stale.v2 (sweeps r_stale, skips r_starting)
                py_r, rs_r = await call_both("session.input.sweep_stale.v2", {"limit": 50})
                assert rs_r == py_r and rs_r["swept"] == 1

                # Second sweep is a no-op
                py_r, rs_r = await call_both("session.input.sweep_stale.v2", {"limit": 50})
                assert rs_r == py_r and rs_r["swept"] == 0

                # 2. session.input.finish.v2 — requeue transient, then deliver with durable_event_id
                py_r, rs_r = await call_both(
                    "session.input.finish.v2",
                    {
                        "receipt_id": r_requeue,
                        "delivery_request_id": "dr-req",
                        "status": "queued",
                        "error": "machine offline",
                        "durable_event_id": None,
                    },
                )
                assert rs_r["found"] == py_r["found"] is True
                assert rs_r["changed"] == py_r["changed"] is True
                assert rs_r["commit_seq"] == py_r["commit_seq"]
                assert norm_receipt(rs_r["receipt"]) == norm_receipt(py_r["receipt"])
                assert rs_r["receipt"]["status"] == "queued"

                py_r, rs_r = await call_both(
                    "session.input.finish.v2",
                    {
                        "receipt_id": r_deliv,
                        "delivery_request_id": "dr-deliv",
                        "status": "delivered",
                        "error": None,
                        "durable_event_id": "evt-delivered-1",
                    },
                )
                assert rs_r["found"] == py_r["found"] is True
                assert rs_r["changed"] == py_r["changed"] is True
                assert rs_r["commit_seq"] == py_r["commit_seq"]
                assert norm_receipt(rs_r["receipt"]) == norm_receipt(py_r["receipt"])
                assert rs_r["receipt"]["durable_event_id"] == "evt-delivered-1"

                # 3. session.input.receipt.upsert.v2 (create + idempotent update + conflict)
                rec_payload = {
                    "owner_id": 5,
                    "session_id": s1,
                    "provider": "claude",
                    "text": "upserted prompt",
                    "intent": "send",
                    "status": "queued",
                    "client_request_id": "cr-upsert-1",
                    "payload_digest": "b" * 64,
                    "device_id": "dev-1",
                    "thread_id": th1,
                    "archive_session_input_id": None,
                    "control_command_id": None,
                    "delivery_request_id": None,
                    "enqueue_archive_projection": False,
                    "error": None,
                    "expires_at": None,
                }
                py_r, rs_r = await call_both("session.input.receipt.upsert.v2", {"receipt": rec_payload})
                assert rs_r["commit_seq"] == py_r["commit_seq"]
                assert norm_receipt(rs_r["receipt"]) == norm_receipt(py_r["receipt"])

                # Conflict when reusing client_request_id with different text
                bad_payload = {**rec_payload, "text": "different text"}
                with pytest.raises(CatalogRemoteError):
                    await py_client.call("session.input.receipt.upsert.v2", {"receipt": bad_payload})
                with pytest.raises(CatalogRemoteError):
                    await rs_client.call("session.input.receipt.upsert.v2", {"receipt": bad_payload})

                # 4. session.input.receipt.read.v2 (with turn + attachment summary, and miss)
                py_r, rs_r = await call_both(
                    "session.input.receipt.read.v2",
                    {"owner_id": 5, "session_id": s1, "client_request_id": "cr-idl"},
                )
                assert rs_r["found"] == py_r["found"] is True
                assert rs_r["commit_seq"] == py_r["commit_seq"]
                assert norm_receipt(rs_r["receipt"]) == norm_receipt(py_r["receipt"])
                assert rs_r["receipt"]["turn"]["turn_id"] == turn_id_link
                assert rs_r["receipt"]["attachments"] == [{"filename": "shot.png", "mime_type": "image/png", "byte_size": 123}]

                py_r, rs_r = await call_both(
                    "session.input.receipt.read.v2",
                    {"owner_id": 5, "session_id": s1, "client_request_id": "missing-cr"},
                )
                assert rs_r == py_r and rs_r["found"] is False

                # 5. session.input.recent.list.v2
                py_r, rs_r = await call_both("session.input.recent.list.v2", {"session_id": s1})
                assert rs_r["queued_count"] == py_r["queued_count"] == 2
                assert rs_r["commit_seq"] == py_r["commit_seq"]
                assert [norm_receipt(x) for x in rs_r["receipts"]] == [norm_receipt(x) for x in py_r["receipts"]]

                # 6. session.input.link_events.v2 (identity by input_event_id, unique text, ambiguous ties)
                expected_id_evt = input_event_id(s1, "cr-idl")
                obs = (now + timedelta(seconds=10)).isoformat()
                cand_ts = (now + timedelta(seconds=5)).isoformat()
                py_r, rs_r = await call_both(
                    "session.input.link_events.v2",
                    {
                        "session_id": s1,
                        "observed_at": obs,
                        "candidates": [
                            {"event_id": expected_id_evt, "timestamp": cand_ts, "text": "whatever"},
                            {
                                "event_id": "evt-text-1",
                                "timestamp": cand_ts,
                                "text": "unique   text prompt [image attached]",
                            },
                            {"event_id": "evt-tie-1", "timestamp": cand_ts, "text": "dup text"},
                            {"event_id": "evt-tie-2", "timestamp": cand_ts, "text": "dup text"},
                        ],
                    },
                )
                assert rs_r == py_r
                assert len(rs_r["linked"]) == 2
                linked_by_eid = {item["durable_event_id"]: item["receipt_id"] for item in rs_r["linked"]}
                assert linked_by_eid == {expected_id_evt: r_id_link, "evt-text-1": r_text_link}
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_control_ops_parity(tmp_path: Path):
    from datetime import timedelta
    from sqlalchemy import text
    from zerg.services.send_command_identity import SEND_TEXT_COMMAND
    from zerg.services.send_command_identity import managed_control_command_id

    base_db = tmp_path / "base_w8d.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    now = datetime.now(UTC)
    t_now = now.replace(microsecond=123456)
    ts_str = t_now.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S.%f")
    valid_until_str = (t_now + timedelta(minutes=10)).replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S.%f")
    s1 = str(uuid4())
    th1 = str(uuid4())
    run1 = str(uuid4())
    r_late = str(uuid4())
    i1 = str(uuid4())
    op1 = str(uuid4())

    with engine.begin() as conn:
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, device_id, primary_thread_id, started_at, updated_at) "
                "VALUES (:sid, 'claude', 'mac', 'dev-1', :th, :ts, :ts)"
            ),
            {"sid": s1, "th": th1, "ts": ts_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads (id, session_id, provider, is_primary, device_id, cwd, created_at, updated_at) "
                "VALUES (:th, :sid, 'claude', 1, 'dev-1', '/app', :ts, :ts)"
            ),
            {"th": th1, "sid": s1, "ts": ts_str},
        )
        conn.execute(
            text("INSERT INTO live_session_runs (id, thread_id, provider, host_id, started_at) VALUES (:rid, :th, 'claude', 'dev-1', :ts)"),
            {"rid": run1, "th": th1, "ts": ts_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_connections "
                "(run_id, adapter_connection_id, lease_generation, control_plane, acquisition_kind, state, "
                "device_id, can_send_input, can_interrupt, can_terminate, can_tail_output, can_resume, "
                "acquired_at, last_health_at, control_source, control_state, control_observed_at, "
                "control_lease_ttl_ms, control_granted_ops_json, control_valid_until) VALUES "
                "(:rid, 'conn-1', 'gen-1', 'managed', 'spawned_control', 'attached', "
                "'dev-1', 1, 1, 0, 1, 1, :ts, :ts, 'provider_control', 'attached', :ts, "
                '600000, \'["interrupt","send_input"]\', :vu)'
            ),
            {"rid": run1, "ts": ts_str, "vu": valid_until_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_input_receipts "
                "(id, owner_id, session_id, provider, device_id, text, intent, status, client_request_id, "
                "origin, delivery_request_id, delivery_attempts, created_at, updated_at) VALUES "
                "(:rec, 5, :sid, 'claude', 'dev-1', 'late send', 'send', 'delivering', 'cr-late', "
                "'user', 'dr-late', 0, :ts, :ts)"
            ),
            {"rec": r_late, "sid": s1, "ts": ts_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_runtime_state "
                "(runtime_key, session_id, thread_id, run_id, provider, device_id, phase, phase_source, "
                "timeline_anchor_at, pending_interaction_id, pending_interaction_kind, pending_interaction_can_respond, "
                "runtime_version, updated_at) VALUES "
                "('rt-1', :sid, :th, :rid, 'claude', 'dev-1', 'blocked', 'hook', :ts, 'rk-1', 'permission_prompt', 1, 2, :ts)"
            ),
            {"sid": s1, "th": th1, "rid": run1, "ts": ts_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_interaction_requests "
                "(id, session_id, runtime_key, run_id, provider, request_key, source, reply_transport, "
                "kind, status, can_respond, projection_json, occurred_at, last_seen_at, created_at, updated_at) VALUES "
                "(:iid, :sid, 'rt-1', :rid, 'claude', 'rk-1', 'claude_permission_gate', 'claude_pretooluse_pull', "
                "'permission_prompt', 'pending', 1, :proj, "
                ":ts, :ts, :ts, :ts)"
            ),
            {
                "iid": i1,
                "sid": s1,
                "rid": run1,
                "proj": '{"id":"p1","title":"Approve","can_respond":true}',
                "ts": ts_str,
            },
        )
    engine.dispose()

    py_db = tmp_path / "py_w8d.db"
    rs_db = tmp_path / "rs_w8d.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8d.sock"
    rs_sock = tmp_path / "rs_w8d.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8d-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8d-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                # 1. control.grant.read.v2 (allowed, not_granted, identity_diverged)
                py_r, rs_r = await call_both(
                    "control.grant.read.v2",
                    {"session_id": s1, "device_id": "dev-1", "provider": "claude", "capability": "send"},
                )
                assert rs_r == py_r and rs_r["allowed"] is True
                assert rs_r["grant"]["connection_id"] == "conn-1"

                py_r, rs_r = await call_both(
                    "control.grant.read.v2",
                    {"session_id": s1, "device_id": "dev-1", "provider": "claude", "capability": "terminate"},
                )
                assert rs_r == py_r and rs_r["allowed"] is False and rs_r["reason"] == "not_granted"

                py_r, rs_r = await call_both(
                    "control.grant.read.v2",
                    {"session_id": s1, "device_id": "other-dev", "provider": "claude", "capability": "send"},
                )
                assert rs_r == py_r and rs_r["allowed"] is False and rs_r["reason"] == "identity_diverged"

                # 2. control.command.prepare.v2 (create, exact replay, conflict)
                prep_params = {
                    "operation_id": op1,
                    "owner_id": 5,
                    "session_id": s1,
                    "device_id": "dev-1",
                    "provider": "claude",
                    "command_type": "session.interrupt",
                    "command_id": "cmd-int-1",
                    "capability": "interrupt",
                    "request_payload": {"reason": "user"},
                    "timeout_secs": 30,
                }
                py_r, rs_r = await call_both("control.command.prepare.v2", prep_params)
                assert rs_r == py_r and rs_r["allowed"] is True and rs_r["exact_replay"] is False

                # Exact replay while still running
                py_r, rs_r = await call_both("control.command.prepare.v2", prep_params)
                assert rs_r == py_r and rs_r["allowed"] is True and rs_r["exact_replay"] is True

                # Idempotency conflict on different payload
                bad_prep = {**prep_params, "request_payload": {"reason": "different"}}
                with pytest.raises(CatalogRemoteError) as py_exc:
                    await py_client.call("control.command.prepare.v2", bad_prep)
                with pytest.raises(CatalogRemoteError) as rs_exc:
                    await rs_client.call("control.command.prepare.v2", bad_prep)
                assert py_exc.value.code == rs_exc.value.code == "conflict"

                # 3. control.command_result.apply.v2 (operation match + late input receipt match)
                py_r, rs_r = await call_both(
                    "control.command_result.apply.v2",
                    {
                        "owner_id": 5,
                        "device_id": "dev-1",
                        "message": {
                            "type": "command_result",
                            "command_id": "cmd-int-1",
                            "ok": True,
                            "result": {"interrupted": True},
                            "error": None,
                            "session_id": s1,
                        },
                    },
                )
                assert rs_r == py_r and rs_r["matched"] is True and rs_r["match_kind"] == "operation"

                # Late reply for r_late via managed_control_command_id
                late_cmd_id = managed_control_command_id(s1, SEND_TEXT_COMMAND, "dr-late")
                py_r, rs_r = await call_both(
                    "control.command_result.apply.v2",
                    {
                        "owner_id": 5,
                        "device_id": "dev-1",
                        "message": {
                            "type": "command_result",
                            "command_id": late_cmd_id,
                            "ok": True,
                            "result": {"exit_code": 0, "transcript_event_id": "evt-late-1"},
                            "error": None,
                            "session_id": s1,
                        },
                    },
                )
                assert rs_r == py_r and rs_r["matched"] is True and rs_r["match_kind"] == "input_receipt"

                # 4. interaction.repair.expire.v2 (dry_run + apply + CAS miss)
                t_repair = (t_now + timedelta(seconds=30)).isoformat()
                py_r, rs_r = await call_both(
                    "interaction.repair.expire.v2",
                    {
                        "session_id": s1,
                        "interaction_id": i1,
                        "expected_updated_at": t_now.isoformat(),
                        "expected_source": "claude_permission_gate",
                        "expected_reply_transport": "claude_pretooluse_pull",
                        "now": t_repair,
                        "dry_run": True,
                    },
                )
                assert rs_r == py_r and rs_r["dry_run"] is True and rs_r["repaired"] is False

                py_r, rs_r = await call_both(
                    "interaction.repair.expire.v2",
                    {
                        "session_id": s1,
                        "interaction_id": i1,
                        "expected_updated_at": t_now.isoformat(),
                        "expected_source": "claude_permission_gate",
                        "expected_reply_transport": "claude_pretooluse_pull",
                        "now": t_repair,
                        "dry_run": False,
                    },
                )
                assert rs_r == py_r and rs_r["repaired"] is True and rs_r["interaction"]["status"] == "expired"

                # Second call -> CAS miss
                py_r, rs_r = await call_both(
                    "interaction.repair.expire.v2",
                    {
                        "session_id": s1,
                        "interaction_id": i1,
                        "expected_updated_at": t_now.isoformat(),
                        "expected_source": "claude_permission_gate",
                        "expected_reply_transport": "claude_pretooluse_pull",
                        "now": t_repair,
                        "dry_run": False,
                    },
                )
                assert rs_r == py_r and rs_r["repaired"] is False and rs_r["reason"] == "compare_and_set_failed"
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_visibility_workspaces_parity(tmp_path: Path):
    from datetime import timedelta
    from sqlalchemy import text

    base_db = tmp_path / "base_w8e.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    now = datetime.now(UTC).replace(microsecond=0)
    t_recent = (now - timedelta(hours=2)).replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    t_older = (now - timedelta(hours=5)).replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    s_human = str(uuid4())
    s_remote = str(uuid4())
    s_test = str(uuid4())
    s_auto = str(uuid4())
    s_child = str(uuid4())
    th_child = str(uuid4())
    r_child = str(uuid4())
    turn_child = str(uuid4())

    with engine.begin() as conn:
        conn.execute(
            text("INSERT INTO users (id, email, is_active, role, created_at) VALUES (5, 'u5@example.com', 1, 'user', :ts)"),
            {"ts": t_older},
        )
        conn.execute(
            text(
                "INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES "
                "('tok-1', 5, 'cinder', 'h1', :ts), ('tok-2', 5, 'cube-ws', 'h2', :ts)"
            ),
            {"ts": t_older},
        )
        # Human local session + remote session + test session (mismatched hidden=0) + automation session (mismatched hidden=0)
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, project, device_id, cwd, git_repo, git_branch, "
                "launch_actor, origin_kind, hidden_from_default_timeline, user_hidden_from_timeline, "
                "started_at, last_activity_at, updated_at) VALUES "
                "(:s_h, 'claude', 'mac', 'zerg', 'cinder', '/Users/david/git/zerg', 'git@github.com:cipher982/longhouse.git', 'main', 'user', NULL, 0, 0, :t1, :t1, :t1), "
                "(:s_r, 'claude', 'linux', 'other', 'cube-ws', '/home/david/git/other', 'https://github.com/cipher982/other.git', 'main', 'user', NULL, 0, 0, :t2, :t2, :t2), "
                "(:s_t, 'claude', 'test', 'zerg', 'cinder', '/Users/david/git/zerg', NULL, NULL, 'user', NULL, 0, 0, :t2, :t2, :t2), "
                "(:s_a, 'claude', 'mac', 'zerg', 'cinder', '/Users/david/git/zerg', NULL, NULL, 'automation', 'hatch_automation', 0, 0, :t2, :t2, :t2)"
            ),
            {"s_h": s_human, "s_r": s_remote, "s_t": s_test, "s_a": s_auto, "t1": t_recent, "t2": t_older},
        )
        conn.execute(
            text(
                "INSERT INTO sessions "
                "(session_id, tenant_id, owner_id, machine_id, provider, environment, project, cwd, "
                "origin_kind, launch_actor, hidden_from_default_timeline, started_at, ended_at, last_activity_at, "
                "commit_seq, created_at, updated_at) VALUES "
                "(:s_t, 't1', '5', 'cinder', 'claude', 'test', 'zerg', '/Users/david/git/zerg', NULL, 'user', 0, :t2, :t2, :t2, 1, :t2, :t2), "
                "(:s_a, 't1', '5', 'cinder', 'claude', 'mac', 'zerg', '/Users/david/git/zerg', 'hatch_automation', 'automation', 0, :t2, :t2, :t2, 1, :t2, :t2)"
            ),
            {"s_t": s_test, "s_a": s_auto, "t2": t_older},
        )
        # Continuation child thread + receipt + turn
        conn.execute(
            text(
                "INSERT INTO live_session_threads "
                "(id, session_id, parent_session_id, provider, is_primary, device_id, cwd, branch_kind, "
                "provider_config_json, created_at, updated_at) VALUES "
                "(:th, :sc, :sh, 'claude', 1, 'cinder', '/Users/david/git/zerg', 'continuation', '{\"effort\":\"high\"}', :t1, :t1)"
            ),
            {"th": th_child, "sc": s_child, "sh": s_human, "t1": t_recent},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_input_receipts "
                "(id, owner_id, session_id, provider, device_id, text, intent, status, client_request_id, origin, created_at, updated_at) VALUES "
                "(:rid, 5, :sc, 'claude', 'cinder', 'continue here', 'auto', 'queued', 'cr-cont-1', 'user', :t1, :t1)"
            ),
            {"rid": r_child, "sc": s_child, "t1": t_recent},
        )
        conn.execute(
            text(
                "INSERT INTO live_console_turns "
                "(id, session_id, thread_id, receipt_id, state, provider, device_id, cwd, model, "
                "fork_from_session_id, created_at, updated_at) VALUES "
                "(:tid, :sc, :th, :rid, 'queued', 'claude', 'cinder', '/Users/david/git/zerg', 'claude-sonnet', :sh, :t1, :t1)"
            ),
            {"tid": turn_child, "sc": s_child, "th": th_child, "rid": r_child, "sh": s_human, "t1": t_recent},
        )
    engine.dispose()

    py_db = tmp_path / "py_w8e.db"
    rs_db = tmp_path / "rs_w8e.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8e.sock"
    rs_sock = tmp_path / "rs_w8e.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8e-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8e-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                # 1. machine.workspace.list.v2 (local + remote home-prefix rewrite)
                py_r, rs_r = await call_both(
                    "machine.workspace.list.v2",
                    {"owner_id": 5, "device_id": "cinder", "limit": 5, "days_back": 30},
                )
                py_r.pop("observed_at", None)
                rs_r.pop("observed_at", None)
                assert rs_r == py_r
                assert [w["path"] for w in rs_r["workspaces"]] == [
                    "/Users/david/git/zerg",
                    "/Users/david/git/other",
                ]

                # 2. session.continuation.lookup.v2 (exact match, conflict, miss)
                py_r, rs_r = await call_both(
                    "session.continuation.lookup.v2",
                    {
                        "lookup": {
                            "parent_session_id": s_human,
                            "owner_id": 5,
                            "client_request_id": "cr-cont-1",
                            "target_device_id": "cinder",
                            "target_cwd": "/Users/david/git/zerg",
                            "message": "continue here",
                        }
                    },
                )
                assert rs_r == py_r and rs_r["found"] is True and rs_r["idempotency_conflict"] is False
                assert rs_r["mechanism"] == "native_fork"

                py_r, rs_r = await call_both(
                    "session.continuation.lookup.v2",
                    {
                        "lookup": {
                            "parent_session_id": s_human,
                            "owner_id": 5,
                            "client_request_id": "cr-cont-1",
                            "target_device_id": "cinder",
                            "message": "different msg",
                        }
                    },
                )
                assert rs_r == py_r and rs_r["found"] is True and rs_r["idempotency_conflict"] is True

                # 3. catalogd.session.reconcile_visibility_all.v2 (dry_run + apply)
                obs = now.isoformat()
                py_r, rs_r = await call_both(
                    "catalogd.session.reconcile_visibility_all.v2",
                    {"apply": False, "observed_at": obs},
                )
                assert rs_r == py_r and rs_r["mode"] == "dry_run" and rs_r["actionable_count"] == 2

                py_r, rs_r = await call_both(
                    "catalogd.session.reconcile_visibility_all.v2",
                    {"apply": True, "observed_at": obs},
                )
                assert rs_r == py_r and rs_r["mode"] == "apply" and rs_r["changed_rows"] == 4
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_console_branch_fallback_parity(tmp_path: Path):
    from datetime import timedelta
    from sqlalchemy import text

    base_db = tmp_path / "base_w8f.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    now = datetime.now(UTC).replace(microsecond=0)
    ts_str = now.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    s_parent = str(uuid4())
    th_parent = str(uuid4())
    s_branch = str(uuid4())
    th_branch = str(uuid4())

    with engine.begin() as conn:
        conn.execute(
            text("INSERT INTO users (id, email, is_active, role, created_at) VALUES (5, 'u5@example.com', 1, 'user', :ts)"),
            {"ts": ts_str},
        )
        conn.execute(
            text("INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES ('tok-5', 5, 'cinder', 'h5', :ts)"),
            {"ts": ts_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_thread_aliases "
                "(thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at) "
                "VALUES (:th, 'claude', 'provider_session_id', 'prov-parent-1', :ts, :ts)"
            ),
            {"th": th_parent, "ts": ts_str},
        )
    engine.dispose()

    py_db = tmp_path / "py_w8f.db"
    rs_db = tmp_path / "rs_w8f.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8f.sock"
    rs_sock = tmp_path / "rs_w8f.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8f-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8f-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def norm_turn(t: dict | None) -> dict | None:
                    if t is None:
                        return None
                    out = dict(t)
                    out.pop("turn_id", None)
                    out.pop("run_id", None)
                    out.pop("receipt_id", None)
                    return out

                # 1. session.console.create.v2 (create + exact replay + conflict)
                create_params = {
                    "session": {
                        "session_id": s_parent,
                        "thread_id": th_parent,
                        "owner_id": 5,
                        "provider": "claude",
                        "device_id": "cinder",
                        "cwd": "/Users/david/git/zerg",
                        "project": "zerg",
                        "provider_config": {"effort": "high", "model": "claude-opus", "permission_mode": "ask"},
                        "started_at": now.isoformat(),
                    }
                }
                py_r, rs_r = await call_both("session.console.create.v2", create_params)
                assert rs_r == py_r and rs_r["created"] is True

                py_r, rs_r = await call_both("session.console.create.v2", create_params)
                assert rs_r == py_r and rs_r["created"] is False and rs_r["exact_replay"] is True

                bad_create = {
                    "session": {**create_params["session"], "cwd": "/other"},
                }
                py_r, rs_r = await call_both("session.console.create.v2", bad_create)
                assert rs_r == py_r and rs_r["idempotency_conflict"] is True

                # 2. session.branch.create.v2 (create + replay + conflict)
                t_br = (now + timedelta(seconds=5)).isoformat()
                br_params = {
                    "branch": {
                        "parent_session_id": s_parent,
                        "session_id": s_branch,
                        "thread_id": th_branch,
                        "owner_id": 5,
                        "message": "fork this branch",
                        "client_request_id": "cr-br-1",
                        "created_at": t_br,
                    }
                }
                py_r, rs_r = await call_both("session.branch.create.v2", br_params)
                assert rs_r["found"] == py_r["found"] is True
                assert rs_r["created"] == py_r["created"] is True
                assert norm_turn(rs_r["turn"]) == norm_turn(py_r["turn"])
                assert rs_r["turn"]["fork_from_provider_thread_id"] == "prov-parent-1"

                # Replay exact
                py_r, rs_r = await call_both("session.branch.create.v2", br_params)
                assert rs_r["created"] == py_r["created"] is False
                assert rs_r["idempotency_conflict"] == py_r["idempotency_conflict"] is False
                assert norm_turn(rs_r["turn"]) == norm_turn(py_r["turn"])

                # 3. session.console.turn.starting_for_device.v2
                py_r, rs_r = await call_both(
                    "session.console.turn.starting_for_device.v2",
                    {"owner_id": 5, "device_id": "cinder"},
                )
                assert rs_r["commit_seq"] == py_r["commit_seq"]
                assert [norm_turn(t) for t in rs_r["turns"]] == [norm_turn(t) for t in py_r["turns"]]
                assert len(rs_r["turns"]) == 1

                # 4. session.continuation.fallback_brief.v2
                t_fb = (now + timedelta(seconds=10)).isoformat()
                py_r, rs_r = await call_both(
                    "session.continuation.fallback_brief.v2",
                    {
                        "fallback": {
                            "session_id": s_branch,
                            "owner_id": 5,
                            "message": "continue with brief",
                            "provider_prompt_prefix": "## Handoff Brief\nContext here.",
                            "client_request_id": "cr-fb-1",
                            "created_at": t_fb,
                        }
                    },
                )
                assert rs_r["found"] == py_r["found"] is True
                assert norm_turn(rs_r["turn"]) == norm_turn(py_r["turn"])
                assert rs_r["turn"]["provider_prompt_prefix"] == "## Handoff Brief\nContext here."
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd debug binary not built")
def test_rust_catalog_writer_console_turns_parity(tmp_path: Path):
    from datetime import timedelta
    from sqlalchemy import text

    base_db = tmp_path / "base_w8g.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    now = datetime.now(UTC).replace(microsecond=0)
    ts_str = now.replace(tzinfo=None).strftime("%Y-%m-%d %H:%M:%S")
    s1 = str(uuid4())
    th1 = str(uuid4())

    with engine.begin() as conn:
        conn.execute(
            text("INSERT INTO users (id, email, is_active, role, created_at) VALUES (5, 'u5@example.com', 1, 'user', :ts)"),
            {"ts": ts_str},
        )
        conn.execute(
            text("INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES ('tok-5', 5, 'cinder', 'h5', :ts)"),
            {"ts": ts_str},
        )
    engine.dispose()

    py_db = tmp_path / "py_w8g.db"
    rs_db = tmp_path / "rs_w8g.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8g.sock"
    rs_sock = tmp_path / "rs_w8g.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8g-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8g-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def norm_turn(t: dict | None) -> dict | None:
                    if t is None:
                        return None
                    out = dict(t)
                    out.pop("turn_id", None)
                    out.pop("run_id", None)
                    out.pop("receipt_id", None)
                    return out

                # Seed Console session via session.console.create.v2
                await call_both(
                    "session.console.create.v2",
                    {
                        "session": {
                            "session_id": s1,
                            "thread_id": th1,
                            "owner_id": 5,
                            "provider": "claude",
                            "device_id": "cinder",
                            "cwd": "/Users/david/git/zerg",
                            "project": "zerg",
                            "provider_config": {"effort": "high", "model": "claude-opus"},
                            "started_at": now.isoformat(),
                        }
                    },
                )

                # 1. Enqueue turn 1 on idle thread -> immediately starting
                t1 = (now + timedelta(seconds=2)).isoformat()
                q1 = {
                    "turn": {
                        "session_id": s1,
                        "owner_id": 5,
                        "message": "first turn",
                        "client_request_id": "cr-t1",
                        "created_at": t1,
                    }
                }
                py_1, rs_1 = await call_both("session.console.turn.enqueue.v2", q1)
                assert rs_1["found"] == py_1["found"] is True
                assert rs_1["created"] == py_1["created"] is True
                assert rs_1["commit_seq"] == py_1["commit_seq"]
                assert norm_turn(rs_1["turn"]) == norm_turn(py_1["turn"])
                assert rs_1["turn"]["state"] == "starting"

                # Exact replay
                py_rep, rs_rep = await call_both("session.console.turn.enqueue.v2", q1)
                assert rs_rep["created"] == py_rep["created"] is False
                assert rs_rep["idempotency_conflict"] == py_rep["idempotency_conflict"] is False
                assert norm_turn(rs_rep["turn"]) == norm_turn(py_rep["turn"])

                # Conflict replay
                py_conf, rs_conf = await call_both(
                    "session.console.turn.enqueue.v2",
                    {"turn": {**q1["turn"], "message": "changed"}},
                )
                assert rs_conf == py_conf and rs_conf["idempotency_conflict"] is True

                # 2. Enqueue turn 2 while turn 1 is starting -> queued
                t2 = (now + timedelta(seconds=4)).isoformat()
                py_2, rs_2 = await call_both(
                    "session.console.turn.enqueue.v2",
                    {
                        "turn": {
                            "session_id": s1,
                            "owner_id": 5,
                            "message": "second turn",
                            "client_request_id": "cr-t2",
                            "created_at": t2,
                        }
                    },
                )
                assert rs_2["created"] == py_2["created"] is True
                assert rs_2["commit_seq"] == py_2["commit_seq"]
                assert norm_turn(rs_2["turn"]) == norm_turn(py_2["turn"])
                assert rs_2["turn"]["state"] == "queued"

                # 3. Update turn 1: stale expected_state -> active -> completed (claims turn 2!)
                t3 = (now + timedelta(seconds=6)).isoformat()
                py_stale = await py_client.call(
                    "session.console.turn.update.v2",
                    {
                        "turn": {
                            "turn_id": py_1["turn"]["turn_id"],
                            "run_id": py_1["turn"]["run_id"],
                            "session_id": s1,
                            "thread_id": th1,
                            "provider": "claude",
                            "device_id": "cinder",
                            "owner_id": 5,
                            "state": "active",
                            "expected_state": "active",
                            "updated_at": t3,
                        }
                    },
                )
                rs_stale = await rs_client.call(
                    "session.console.turn.update.v2",
                    {
                        "turn": {
                            "turn_id": rs_1["turn"]["turn_id"],
                            "run_id": rs_1["turn"]["run_id"],
                            "session_id": s1,
                            "thread_id": th1,
                            "provider": "claude",
                            "device_id": "cinder",
                            "owner_id": 5,
                            "state": "active",
                            "expected_state": "active",
                            "updated_at": t3,
                        }
                    },
                )
                assert rs_stale["stale"] == py_stale["stale"] is True
                assert rs_stale["applied"] == py_stale["applied"] is False
                assert norm_turn(rs_stale["turn"]) == norm_turn(py_stale["turn"])

                # Transition starting -> active
                py_act = await py_client.call(
                    "session.console.turn.update.v2",
                    {
                        "turn": {
                            "turn_id": py_1["turn"]["turn_id"],
                            "run_id": py_1["turn"]["run_id"],
                            "session_id": s1,
                            "thread_id": th1,
                            "provider": "claude",
                            "device_id": "cinder",
                            "owner_id": 5,
                            "state": "active",
                            "expected_state": "starting",
                            "updated_at": t3,
                        }
                    },
                )
                rs_act = await rs_client.call(
                    "session.console.turn.update.v2",
                    {
                        "turn": {
                            "turn_id": rs_1["turn"]["turn_id"],
                            "run_id": rs_1["turn"]["run_id"],
                            "session_id": s1,
                            "thread_id": th1,
                            "provider": "claude",
                            "device_id": "cinder",
                            "owner_id": 5,
                            "state": "active",
                            "expected_state": "starting",
                            "updated_at": t3,
                        }
                    },
                )
                assert rs_act["applied"] == py_act["applied"] is True
                assert rs_act["commit_seq"] == py_act["commit_seq"]
                assert norm_turn(rs_act["turn"]) == norm_turn(py_act["turn"])

                # Transition active -> completed (auto-claims turn 2 as next_turn!)
                t4 = (now + timedelta(seconds=8)).isoformat()
                py_done = await py_client.call(
                    "session.console.turn.update.v2",
                    {
                        "turn": {
                            "turn_id": py_1["turn"]["turn_id"],
                            "run_id": py_1["turn"]["run_id"],
                            "session_id": s1,
                            "thread_id": th1,
                            "provider": "claude",
                            "device_id": "cinder",
                            "owner_id": 5,
                            "state": "completed",
                            "updated_at": t4,
                        }
                    },
                )
                rs_done = await rs_client.call(
                    "session.console.turn.update.v2",
                    {
                        "turn": {
                            "turn_id": rs_1["turn"]["turn_id"],
                            "run_id": rs_1["turn"]["run_id"],
                            "session_id": s1,
                            "thread_id": th1,
                            "provider": "claude",
                            "device_id": "cinder",
                            "owner_id": 5,
                            "state": "completed",
                            "updated_at": t4,
                        }
                    },
                )
                assert rs_done["applied"] == py_done["applied"] is True
                assert rs_done["commit_seq"] == py_done["commit_seq"]
                assert norm_turn(rs_done["turn"]) == norm_turn(py_done["turn"])
                assert norm_turn(rs_done["next_turn"]) == norm_turn(py_done["next_turn"])
                assert rs_done["next_turn"]["state"] == "starting"
                assert rs_done["next_turn"]["message"] == "second turn"

                # Exact replay of completed -> returns next_turn
                py_done_rep = await py_client.call(
                    "session.console.turn.update.v2",
                    {
                        "turn": {
                            "turn_id": py_1["turn"]["turn_id"],
                            "run_id": py_1["turn"]["run_id"],
                            "session_id": s1,
                            "thread_id": th1,
                            "provider": "claude",
                            "device_id": "cinder",
                            "owner_id": 5,
                            "state": "completed",
                            "updated_at": t4,
                        }
                    },
                )
                rs_done_rep = await rs_client.call(
                    "session.console.turn.update.v2",
                    {
                        "turn": {
                            "turn_id": rs_1["turn"]["turn_id"],
                            "run_id": rs_1["turn"]["run_id"],
                            "session_id": s1,
                            "thread_id": th1,
                            "provider": "claude",
                            "device_id": "cinder",
                            "owner_id": 5,
                            "state": "completed",
                            "updated_at": t4,
                        }
                    },
                )
                assert rs_done_rep["exact_replay"] == py_done_rep["exact_replay"] is True
                assert norm_turn(rs_done_rep["next_turn"]) == norm_turn(py_done_rep["next_turn"])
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


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd binary not built")
def test_rust_catalog_writer_launch_facts_w8h_parity(tmp_path: Path) -> None:
    """Phase 2b-W8h: continuation create, provider facts insert (with turn sealing &
    delegation reconciliation), and managed-local launch create/finish."""
    import json
    import sqlite3

    base_db = tmp_path / "base_w8h.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    engine.dispose()

    now = datetime.now(UTC).replace(microsecond=0)
    now_naive = now.replace(tzinfo=None)
    now_iso = now.isoformat().replace("+00:00", "Z")
    exp_iso = (now + timedelta(minutes=5)).isoformat().replace("+00:00", "Z")

    parent_sid = "11111111-1111-4111-8111-111111111101"
    parent_tid = "11111111-1111-4111-8111-111111111102"
    child_sid_brief = "22222222-2222-4222-8222-222222222201"
    child_tid_brief = "22222222-2222-4222-8222-222222222202"
    child_sid_fork = "33333333-3333-4333-8333-333333333301"
    child_tid_fork = "33333333-3333-4333-8333-333333333302"
    facts_sid = "44444444-4444-4444-8444-444444444401"
    facts_epoch = "44444444-4444-4444-8444-444444444402"
    facts_run = "44444444-4444-4444-8444-444444444403"
    launch_sid_ok = "55555555-5555-4555-8555-555555555501"
    launch_sid_fail = "66666666-6666-4666-8666-666666666601"
    launch_sid_conflict = "77777777-7777-4777-8777-777777777701"

    conn = sqlite3.connect(str(base_db))
    try:
        conn.execute(
            "INSERT INTO users (id, email, is_active, role, created_at) VALUES (1, 'owner@example.com', 1, 'user', ?)",
            (now_naive.isoformat(sep=" "),),
        )
        conn.execute(
            "INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES ('tok-w8h', 1, 'mac-1', 'hw8h', ?)",
            (now_naive.isoformat(sep=" "),),
        )
        conn.execute(
            """INSERT INTO live_session_catalog (
                session_id, provider, environment, project, device_id, device_name,
                cwd, started_at, last_activity_at, user_messages, assistant_messages, tool_calls,
                anchor_title, anchor_title_source, summary_title, first_user_message_preview,
                primary_thread_id, origin_kind, created_at, updated_at
            ) VALUES (?, 'claude', 'development', 'zerg', 'mac-1', 'mac-1',
                      '/repo/zerg', ?, ?, 2, 2, 1,
                      'Root Anchor', 'user', 'Root Summary', 'First msg',
                      ?, 'console', ?, ?)""",
            (
                parent_sid,
                now_naive.isoformat(sep=" "),
                now_naive.isoformat(sep=" "),
                parent_tid,
                now_naive.isoformat(sep=" "),
                now_naive.isoformat(sep=" "),
            ),
        )
        conn.execute(
            """INSERT INTO live_session_threads (
                id, session_id, provider, device_id, cwd, provider_config_json,
                branch_kind, is_primary, created_at, updated_at
            ) VALUES (?, ?, 'claude', 'mac-1', '/repo/zerg', '{"effort":"high","model":"old-model"}',
                      'root', 1, ?, ?)""",
            (parent_tid, parent_sid, now_naive.isoformat(sep=" "), now_naive.isoformat(sep=" ")),
        )
        conn.execute(
            """INSERT INTO live_session_thread_aliases (
                thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at
            ) VALUES (?, 'claude', 'provider_session_id', 'native-parent-123', ?, ?)""",
            (parent_tid, now_naive.isoformat(sep=" "), now_naive.isoformat(sep=" ")),
        )
        conn.execute(
            """INSERT INTO live_session_launch_attempts (
                session_id, thread_id, provider, host_id, owner_id,
                execution_lifetime, command_id, state, created_at, updated_at
            ) VALUES (?, ?, 'claude', 'mac-1', 1, 'live_control', 'cmd-parent-1', 'adopted', ?, ?)""",
            (parent_sid, parent_tid, now_naive.isoformat(sep=" "), now_naive.isoformat(sep=" ")),
        )
        delegation_sources = json.dumps(
            {
                "claude_hook": {
                    "count": 1,
                    "kinds": {"subagent": 1},
                    "items": [
                        {
                            "id": "task-bg-1",
                            "kind": "subagent",
                            "status": "running",
                            "description": "background agent",
                            "first_observed_at": now_iso,
                        }
                    ],
                    "observed_at": now_iso,
                    "valid_until": exp_iso,
                }
            }
        )
        conn.execute(
            """INSERT INTO live_session_state (
                session_id, updated_commit_seq, updated_at,
                delegation_run_id, delegation_count, delegation_valid_until, delegation_sources_json
            ) VALUES (?, 1, ?, ?, 1, ?, ?)""",
            (
                facts_sid,
                now_naive.isoformat(sep=" "),
                facts_run,
                (now + timedelta(minutes=5)).replace(tzinfo=None).isoformat(sep=" "),
                delegation_sources,
            ),
        )
        conn.commit()
    finally:
        conn.close()

    py_db = tmp_path / "py_w8h.db"
    rs_db = tmp_path / "rs_w8h.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8h.sock"
    rs_sock = tmp_path / "rs_w8h.sock"
    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8h-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8h-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def scrub_turn(res: dict) -> dict:
                    out = json.loads(json.dumps(res))
                    if isinstance(out.get("turn"), dict):
                        for k in ("turn_id", "receipt_id", "run_id"):
                            if out["turn"].get(k):
                                out["turn"][k] = "<uuid>"
                    return out

                # 1. session.continuation.create.v2 — handoff_brief + exact replay + conflict + native_fork
                brief_req = {
                    "continuation": {
                        "parent_session_id": parent_sid,
                        "session_id": child_sid_brief,
                        "thread_id": child_tid_brief,
                        "owner_id": 1,
                        "target_device_id": "mac-2",
                        "target_cwd": "/repo/zerg-2",
                        "message": "Continue on mac-2",
                        "client_request_id": "cont-req-1",
                        "mechanism": "handoff_brief",
                        "provider_prompt_prefix": "Summary: prior work",
                        "created_at": now_iso,
                    }
                }
                py_r, rs_r = await call_both("session.continuation.create.v2", brief_req)
                assert scrub_turn(py_r) == scrub_turn(rs_r)

                py_rep, rs_rep = await call_both("session.continuation.create.v2", brief_req)
                assert scrub_turn(py_rep) == scrub_turn(rs_rep)
                assert rs_rep["created"] is False and rs_rep["idempotency_conflict"] is False

                conflict_req = json.loads(json.dumps(brief_req))
                conflict_req["continuation"]["message"] = "Different message"
                py_conf, rs_conf = await call_both("session.continuation.create.v2", conflict_req)
                assert py_conf == rs_conf
                assert rs_conf["idempotency_conflict"] is True

                fork_req = {
                    "continuation": {
                        "parent_session_id": parent_sid,
                        "session_id": child_sid_fork,
                        "thread_id": child_tid_fork,
                        "owner_id": 1,
                        "target_device_id": "mac-2",
                        "target_cwd": "/repo/zerg-2",
                        "message": "Fork natively",
                        "client_request_id": "cont-req-2",
                        "mechanism": "native_fork",
                        "model": "claude-opus-4-6",
                        "created_at": now_iso,
                    }
                }
                py_fk, rs_fk = await call_both("session.continuation.create.v2", fork_req)
                assert scrub_turn(py_fk) == scrub_turn(rs_fk)
                assert rs_fk["mechanism"] == "native_fork"
                assert rs_fk["turn"]["fork_from_provider_thread_id"] == "native-parent-123"

                # 2. session.provider_facts.insert.v2 — turn sealing + delegation reconciliation + duplicate no-op
                facts_req = {
                    "session_id": facts_sid,
                    "source_epoch": facts_epoch,
                    "provider_facts": [
                        {
                            "kind": "delegation.background",
                            "at": now_iso,
                            "source_position": 10,
                            "payload": {"task_id": "task-bg-1", "tool_name": "Agent"},
                        },
                        {
                            "kind": "turn.end",
                            "at": now_iso,
                            "source_position": 20,
                            "payload": {"outcome": "completed"},
                        },
                        {
                            "kind": "delegation.task_notification",
                            "at": (now + timedelta(seconds=10)).isoformat().replace("+00:00", "Z"),
                            "source_position": 30,
                            "payload": {"task_id": "task-bg-1", "status": "completed", "summary": "done"},
                        },
                        {
                            "kind": "turn.end",
                            "at": (now + timedelta(seconds=12)).isoformat().replace("+00:00", "Z"),
                            "source_position": 40,
                            "payload": {"outcome": "completed"},
                        },
                    ],
                }
                py_pf, rs_pf = await call_both("session.provider_facts.insert.v2", facts_req)
                assert py_pf["inserted"] == rs_pf["inserted"] == 6
                assert py_pf["delegation_reconciled"] == rs_pf["delegation_reconciled"] == 1

                py_pf2, rs_pf2 = await call_both("session.provider_facts.insert.v2", facts_req)
                assert py_pf2["inserted"] == rs_pf2["inserted"] == 0

                for db_path in (py_db, rs_db):
                    c = sqlite3.connect(str(db_path))
                    try:
                        sealed_rows = c.execute(
                            "SELECT source_position, payload_json FROM session_provider_facts "
                            "WHERE session_id = ? AND kind = 'turn.pending_background' ORDER BY source_position ASC",
                            (facts_sid,),
                        ).fetchall()
                        assert len(sealed_rows) == 2
                        assert json.loads(sealed_rows[0][1])["count"] == 1
                        assert json.loads(sealed_rows[1][1])["count"] == 0
                        del_count = c.execute(
                            "SELECT delegation_count FROM live_session_state WHERE session_id = ?",
                            (facts_sid,),
                        ).fetchone()[0]
                        assert del_count == 0
                    finally:
                        c.close()

                # 3. session.launch.local.create.v2 — create, exact replay, conflict
                def make_launch(sid: str, psid: str | None) -> dict:
                    return {
                        "launch": {
                            "owner_id": 1,
                            "git_repo": "cipher982/longhouse",
                            "git_branch": "main",
                            "started_at": now_iso,
                            "expires_at": exp_iso,
                            "plan": {
                                "session_id": sid,
                                "provider": "claude",
                                "provider_session_id": psid,
                                "device_id": "mac-1",
                                "cwd": "/repo/zerg",
                                "project": "zerg",
                                "display_name": "Local Launch",
                                "managed_session_name": "lh-claude-1",
                                "permission_mode": "provider_local",
                                "launch_actor": "user",
                                "launch_surface": "cli",
                                "managed_transport": "claude_channel_bridge",
                                "attach_command": "claude --resume",
                                "provider_config": {"model": "claude-opus-4-6"},
                            },
                        }
                    }

                launch_ok = make_launch(launch_sid_ok, "psid-launch-1")
                py_l1, rs_l1 = await call_both("session.launch.local.create.v2", launch_ok)
                assert {k: v for k, v in py_l1.items() if k != "commit_seq"} == {k: v for k, v in rs_l1.items() if k != "commit_seq"}
                assert rs_l1["created"] is True

                py_l1_rep, rs_l1_rep = await call_both("session.launch.local.create.v2", launch_ok)
                assert {k: v for k, v in py_l1_rep.items() if k != "commit_seq"} == {
                    k: v for k, v in rs_l1_rep.items() if k != "commit_seq"
                }
                assert rs_l1_rep["created"] is False and rs_l1_rep["exact_replay"] is True

                launch_conf = make_launch(launch_sid_conflict, "psid-launch-1")
                for client in (py_client, rs_client):
                    with pytest.raises(CatalogRemoteError) as exc_info:
                        await client.call("session.launch.local.create.v2", launch_conf)
                    assert exc_info.value.code == "conflict"

                # 4. session.launch.local.finish.v2 — adopted + exact replay + failed with error formatting
                finish_ok = {
                    "outcome": {
                        "session_id": launch_sid_ok,
                        "run_id": rs_l1["run_id"],
                        "owner_id": 1,
                        "device_id": "mac-1",
                        "state": "adopted",
                        "error_code": None,
                        "error_message": None,
                        "observed_at": (now + timedelta(seconds=5)).isoformat().replace("+00:00", "Z"),
                    }
                }
                py_f1, rs_f1 = await call_both("session.launch.local.finish.v2", finish_ok)
                assert {k: v for k, v in py_f1.items() if k != "commit_seq"} == {k: v for k, v in rs_f1.items() if k != "commit_seq"}
                assert rs_f1["launch"]["launch_state"] == "live"

                py_f1_rep, rs_f1_rep = await call_both("session.launch.local.finish.v2", finish_ok)
                assert {k: v for k, v in py_f1_rep.items() if k != "commit_seq"} == {
                    k: v for k, v in rs_f1_rep.items() if k != "commit_seq"
                }
                assert rs_f1_rep["exact_replay"] is True

                launch_fail = make_launch(launch_sid_fail, "psid-launch-2")
                py_l2, rs_l2 = await call_both("session.launch.local.create.v2", launch_fail)
                finish_fail = {
                    "outcome": {
                        "session_id": launch_sid_fail,
                        "run_id": rs_l2["run_id"],
                        "owner_id": 1,
                        "device_id": "mac-1",
                        "state": "failed",
                        "error_code": "launch_timeout",
                        "error_message": "provider did not start",
                        "observed_at": (now + timedelta(seconds=15)).isoformat().replace("+00:00", "Z"),
                    }
                }
                py_f2, rs_f2 = await call_both("session.launch.local.finish.v2", finish_fail)
                assert {k: v for k, v in py_f2.items() if k != "commit_seq"} == {k: v for k, v in rs_f2.items() if k != "commit_seq"}
                assert rs_f2["launch"]["launch_state"] == "launch_failed"
                assert rs_f2["launch"]["launch_error_message"] == "Launch timed out: provider did not start"
            finally:
                await py_daemon.close()

        asyncio.run(run_scenario())
    finally:
        rs_proc.terminate()
        try:
            rs_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            rs_proc.kill()


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd binary not built")
def test_rust_catalog_writer_interactions_w8ia_parity(tmp_path: Path) -> None:
    """Phase 2b-W8i-a: all 5 interaction RPCs (register, list, resolve, decision.read, expire_due)."""
    import sqlite3

    base_db = tmp_path / "base_w8ia.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    engine.dispose()

    now = datetime.now(UTC).replace(microsecond=0)
    now_naive = now.replace(tzinfo=None)
    now_iso = now.isoformat().replace("+00:00", "Z")
    future_iso = (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z")
    past_iso = (now - timedelta(minutes=5)).isoformat().replace("+00:00", "Z")

    sid = "11111111-1111-4111-8111-111111111201"
    missing_sid = "11111111-1111-4111-8111-111111111299"

    conn = sqlite3.connect(str(base_db))
    try:
        conn.execute(
            """INSERT INTO live_session_catalog (
                session_id, provider, environment, project, device_id, device_name,
                cwd, started_at, last_activity_at, user_messages, assistant_messages, tool_calls,
                origin_kind, created_at, updated_at
            ) VALUES (?, 'claude', 'development', 'zerg', 'mac-1', 'mac-1',
                      '/repo/zerg', ?, ?, 1, 1, 0, 'console', ?, ?)""",
            (
                sid,
                now_naive.isoformat(sep=" "),
                now_naive.isoformat(sep=" "),
                now_naive.isoformat(sep=" "),
                now_naive.isoformat(sep=" "),
            ),
        )
        conn.commit()
    finally:
        conn.close()

    py_db = tmp_path / "py_w8ia.db"
    rs_db = tmp_path / "rs_w8ia.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8ia.sock"
    rs_sock = tmp_path / "rs_w8ia.sock"
    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8ia-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8ia-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def strip_seq(d: dict) -> dict:
                    return {k: v for k, v in d.items() if k != "commit_seq"}

                # 1. interaction.register.v2 — missing session -> conflict
                missing_req = {
                    "interaction": {
                        "session_id": missing_sid,
                        "runtime_key": f"claude:{missing_sid}",
                        "provider": "claude",
                        "device_id": "mac-1",
                        "source": "claude_permission_gate",
                        "reply_transport": "claude_pretooluse_pull",
                        "provider_request_id": "perm-missing",
                        "request_key": f"claude:{missing_sid}:perm-missing",
                        "kind": "permission_prompt",
                        "tool_name": "Bash",
                        "title": "Run shell command",
                        "summary": "ls -la",
                        "request_payload": {"question": "Allow Bash?"},
                        "can_respond": True,
                        "occurred_at": now_iso,
                        "expires_at": future_iso,
                        "single_active": True,
                    }
                }
                for client in (py_client, rs_client):
                    with pytest.raises(CatalogRemoteError) as exc_info:
                        await client.call("interaction.register.v2", missing_req)
                    assert exc_info.value.code == "conflict"

                # 2. Register active permission_prompt
                perm_req = {
                    "interaction": {
                        "session_id": sid,
                        "runtime_key": f"claude:{sid}",
                        "provider": "claude",
                        "device_id": "mac-1",
                        "source": "claude_permission_gate",
                        "reply_transport": "claude_pretooluse_pull",
                        "provider_request_id": "perm-1",
                        "request_key": f"claude:{sid}:perm-1",
                        "kind": "permission_prompt",
                        "tool_name": "Bash",
                        "title": "Run Bash",
                        "summary": "echo hi",
                        "request_payload": {"question": "Allow Bash?", "options": ["Allow", "Deny"]},
                        "can_respond": True,
                        "occurred_at": now_iso,
                        "expires_at": future_iso,
                        "single_active": True,
                    }
                }
                py_reg, rs_reg = await call_both("interaction.register.v2", perm_req)
                assert strip_seq(py_reg) == strip_seq(rs_reg)
                iid_1 = rs_reg["interaction"]["id"]

                # 3. interaction.list.v2 (pending)
                py_list, rs_list = await call_both(
                    "interaction.list.v2",
                    {"session_id": sid, "status": "pending", "limit": 10},
                )
                assert strip_seq(py_list) == strip_seq(rs_list)
                assert rs_list["total"] == 1

                # 4. interaction.decision.read.v2 (pending)
                py_dec1, rs_dec1 = await call_both(
                    "interaction.decision.read.v2",
                    {"session_id": sid, "interaction_id": iid_1, "request_key": None},
                )
                assert (
                    strip_seq(py_dec1)
                    == strip_seq(rs_dec1)
                    == {
                        "found": True,
                        "resolved": False,
                        "decision": None,
                        "reason": None,
                    }
                )

                # 5. interaction.resolve.v2 (allow)
                resolve_req = {
                    "session_id": sid,
                    "interaction_id": iid_1,
                    "status": "resolved",
                    "response_payload": {"permissionDecision": "allow", "permissionDecisionReason": "User approved"},
                    "response_text": "Approved",
                    "resolved_at": (now + timedelta(seconds=2)).isoformat().replace("+00:00", "Z"),
                }
                py_res, rs_res = await call_both("interaction.resolve.v2", resolve_req)
                assert strip_seq(py_res) == strip_seq(rs_res)
                assert rs_res["resolved"] is True

                # Double resolve -> not_pending
                py_res2, rs_res2 = await call_both("interaction.resolve.v2", resolve_req)
                assert strip_seq(py_res2) == strip_seq(rs_res2)
                assert rs_res2["resolved"] is False and rs_res2["reason"] == "not_pending"

                # Decision read now returns allow
                py_dec2, rs_dec2 = await call_both(
                    "interaction.decision.read.v2",
                    {"session_id": sid, "interaction_id": None, "request_key": f"claude:{sid}:perm-1"},
                )
                assert (
                    strip_seq(py_dec2)
                    == strip_seq(rs_dec2)
                    == {
                        "found": True,
                        "resolved": True,
                        "decision": "allow",
                        "reason": "User approved",
                    }
                )

                # 6. Register already-overdue permission_prompt, test expire_due dry_run then real apply
                overdue_req = {
                    "interaction": {
                        "session_id": sid,
                        "runtime_key": f"claude:{sid}",
                        "provider": "claude",
                        "device_id": "mac-1",
                        "source": "claude_permission_gate",
                        "reply_transport": "claude_pretooluse_pull",
                        "provider_request_id": "perm-2",
                        "request_key": f"claude:{sid}:perm-2",
                        "kind": "permission_prompt",
                        "tool_name": "Write",
                        "title": "Write file",
                        "summary": "foo.txt",
                        "request_payload": {"question": "Allow Write?"},
                        "can_respond": True,
                        "occurred_at": (now + timedelta(seconds=5)).isoformat().replace("+00:00", "Z"),
                        "expires_at": past_iso,
                        "single_active": True,
                    }
                }
                py_reg2, rs_reg2 = await call_both("interaction.register.v2", overdue_req)
                assert strip_seq(py_reg2) == strip_seq(rs_reg2)

                # dry_run
                py_dry, rs_dry = await call_both(
                    "interaction.expire_due.v2",
                    {"now": (now + timedelta(seconds=10)).isoformat().replace("+00:00", "Z"), "session_id": sid, "dry_run": True},
                )
                assert strip_seq(py_dry) == strip_seq(rs_dry)
                assert rs_dry["dry_run"] is True and rs_dry["candidate_count"] == 1 and rs_dry["expired_count"] == 0

                # apply
                py_exp, rs_exp = await call_both(
                    "interaction.expire_due.v2",
                    {"now": (now + timedelta(seconds=10)).isoformat().replace("+00:00", "Z"), "session_id": sid, "dry_run": False},
                )
                assert strip_seq(py_exp) == strip_seq(rs_exp)
                assert rs_exp["expired_count"] == 1
            finally:
                await py_daemon.close()

        asyncio.run(run_scenario())
    finally:
        rs_proc.terminate()
        try:
            rs_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            rs_proc.kill()


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd binary not built")
def test_rust_catalog_writer_session_facts_w8ja_parity(tmp_path: Path) -> None:
    """Phase 2b-W8j-a: session.read.v2, session.read.batch.v2, session.shadow_state.read.v2,
    session.shadow_state.read.batch.v2, session.shadow_state.health.v2."""
    import json
    import sqlite3

    base_db = tmp_path / "base_w8ja.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    engine.dispose()

    now = datetime.now(UTC).replace(microsecond=0)
    now_naive = now.replace(tzinfo=None)
    now_iso = now.isoformat().replace("+00:00", "Z")
    future_iso = (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z")

    sid1 = "11111111-1111-4111-8111-111111111301"
    tid1 = "11111111-1111-4111-8111-111111111302"
    rid1 = "11111111-1111-4111-8111-111111111303"
    sid2 = "22222222-2222-4222-8222-222222222301"

    conn = sqlite3.connect(str(base_db))
    try:
        ts = now_naive.isoformat(sep=" ")
        conn.execute(
            "INSERT INTO users (id, email, is_active, role, created_at) VALUES (1, 'owner@example.com', 1, 'user', ?)",
            (ts,),
        )
        conn.execute(
            "INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES ('tok-w8ja', 1, 'mac-1', 'hw8ja', ?)",
            (ts,),
        )
        conn.execute(
            "INSERT INTO live_sessions (session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) "
            "VALUES (?, '1', 'claude', 'mac-1', 'observed', ?, ?, ?)",
            (sid1, ts, ts, ts),
        )
        conn.execute(
            """INSERT INTO live_session_catalog (
                session_id, provider, environment, project, device_id, device_name,
                cwd, started_at, last_activity_at, user_messages, assistant_messages, tool_calls,
                summary_title, anchor_title, anchor_title_source, first_user_message_preview,
                primary_thread_id, origin_kind, created_at, updated_at
            ) VALUES (?, 'claude', 'development', 'zerg', 'mac-1', 'mac-1',
                      '/repo/zerg', ?, ?, 3, 4, 2,
                      'Session Title', 'Anchor Title', 'user', 'Hello world',
                      ?, 'console', ?, ?)""",
            (sid1, ts, ts, tid1, ts, ts),
        )
        conn.execute(
            """INSERT INTO live_session_threads (
                id, session_id, provider, device_id, cwd, provider_config_json,
                branch_kind, is_primary, created_at, updated_at
            ) VALUES (?, ?, 'claude', 'mac-1', '/repo/zerg', '{}', 'root', 1, ?, ?)""",
            (tid1, sid1, ts, ts),
        )
        conn.execute(
            """INSERT INTO live_session_runs (
                id, thread_id, provider, host_id, cwd, launch_origin, started_at
            ) VALUES (?, ?, 'claude', 'mac-1', '/repo/zerg', 'longhouse_spawned', ?)""",
            (rid1, tid1, ts),
        )
        conn.execute(
            """INSERT INTO live_session_connections (
                run_id, adapter_connection_id, lease_generation, control_plane, acquisition_kind,
                state, device_id, can_send_input, can_interrupt, can_terminate, can_tail_output,
                can_resume, acquired_at, last_health_at, control_source, control_state,
                control_observed_at, control_lease_ttl_ms, control_terminal_attached,
                control_granted_ops_json, control_valid_until
            ) VALUES (?, 'conn-1', 'gen-1', 'claude_channel_bridge', 'spawned_control',
                      'attached', 'mac-1', 1, 1, 1, 1, 1, ?, ?, 'claude_channel', 'attached',
                      ?, 60000, 1, '["interrupt","send_input"]', ?)""",
            (rid1, ts, ts, ts, (now + timedelta(minutes=1)).replace(tzinfo=None).isoformat(sep=" ")),
        )
        act_sources = json.dumps(
            {
                "claude_hook": {
                    "provider": "claude",
                    "kind": "working",
                    "observed_at": now_iso,
                    "valid_until": future_iso,
                    "received_at": now_iso,
                }
            }
        )
        conn.execute(
            """INSERT INTO live_session_state (
                session_id, updated_commit_seq, updated_at,
                activity_run_id, activity_kind, activity_observed_at, activity_sources_json,
                runtime_meta_json, runtime_meta_updated_at
            ) VALUES (?, 5, ?, ?, 'working', ?, ?, '{"provider_failures":[{"at":"2026-12-12T00:00:00Z","error":"rate_limit"}]}', ?)""",
            (sid1, ts, rid1, ts, act_sources, ts),
        )
        hb_res = json.dumps(
            {
                "shadow_reducer": {
                    "status": "applied",
                    "changed_heads": 2,
                    "duplicates": 1,
                    "stale": 0,
                    "conflicts": 0,
                    "identity_binding": {"bound": 1, "matched": 1, "unbound": 0, "mismatched": 0},
                },
                "shadow_parity": {"status": "disabled", "deltas": 0, "missing_heads": 0},
            }
        )
        conn.execute(
            """INSERT INTO live_heartbeat_stamps (
                device_id, received_at, is_offline, catalog_result_json
            ) VALUES ('mac-1', ?, 0, ?)""",
            (ts, hb_res),
        )
        conn.commit()
    finally:
        conn.close()

    py_db = tmp_path / "py_w8ja.db"
    rs_db = tmp_path / "rs_w8ja.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8ja.sock"
    rs_sock = tmp_path / "rs_w8ja.sock"
    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8ja-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8ja-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def strip_obs(d: dict) -> dict:
                    return {k: v for k, v in d.items() if k != "observed_at"}

                # 1. session.read.v2
                py_r1, rs_r1 = await call_both("session.read.v2", {"session_id": sid1, "owner_id": 1})
                assert strip_obs(py_r1) == strip_obs(rs_r1)
                assert rs_r1["found"] is True

                # 2. session.read.batch.v2
                py_rb, rs_rb = await call_both(
                    "session.read.batch.v2",
                    {"session_ids": [sid1, sid2], "owner_id": 1},
                )
                assert strip_obs(py_rb) == strip_obs(rs_rb)
                assert len(rs_rb["facts"]) == 1

                # 3. session.shadow_state.read.v2
                py_ss1, rs_ss1 = await call_both(
                    "session.shadow_state.read.v2",
                    {"session_id": sid1, "owner_id": 1},
                )
                assert strip_obs(py_ss1) == strip_obs(rs_ss1)
                assert rs_ss1["found"] is True and rs_ss1["head_count"] == 2

                # 4. session.shadow_state.read.batch.v2
                py_ssb, rs_ssb = await call_both(
                    "session.shadow_state.read.batch.v2",
                    {"session_ids": [sid1, sid2], "owner_id": 1},
                )
                assert strip_obs(py_ssb) == strip_obs(rs_ssb)
                assert len(rs_ssb["sessions"]) == 2
                assert rs_ssb["sessions"][0]["found"] is True
                assert rs_ssb["sessions"][1]["found"] is False

                # 5. session.shadow_state.health.v2
                py_h, rs_h = await call_both("session.shadow_state.health.v2", {"owner_id": 1})
                assert strip_obs(py_h) == strip_obs(rs_h)
                assert rs_h["found"] is True
                assert rs_h["recent_batches"]["sample_size"] == 1
            finally:
                await py_daemon.close()

        asyncio.run(run_scenario())
    finally:
        rs_proc.terminate()
        try:
            rs_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            rs_proc.kill()


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd binary not built")
def test_rust_catalog_writer_session_views_w8jb_parity(tmp_path: Path):
    """Cross-language golden parity for Slice 2b-W8j-b (6 RPCs):
    - session.input.activity.read.v2
    - session.console.turn.current.v2
    - session.subagents.list.v2
    - session.input.claim.v2
    - session.launch.local.resume.v2
    - session.repair.codex_launch_visibility.v2
    """
    import json
    import uuid

    from sqlalchemy import text

    now = datetime.now(UTC).replace(microsecond=0)
    t_past = (now - timedelta(seconds=30)).strftime("%Y-%m-%d %H:%M:%S")
    t_future = (now + timedelta(minutes=10)).strftime("%Y-%m-%d %H:%M:%S")
    t_start_iso = now.isoformat()
    t_exp_iso = (now + timedelta(minutes=5)).isoformat()

    sid_helm = str(uuid.uuid4())
    th_helm = str(uuid.uuid4())
    run_helm = str(uuid.uuid4())
    rcpt_helm = str(uuid.uuid4())

    sid_console = str(uuid.uuid4())
    th_console = str(uuid.uuid4())
    turn_console = str(uuid.uuid4())
    rcpt_console = str(uuid.uuid4())

    sid_parent = str(uuid.uuid4())
    sid_child = str(uuid.uuid4())

    sid_resume = str(uuid.uuid4())
    th_resume = str(uuid.uuid4())
    run_resume_old = str(uuid.uuid4())

    sid_codex = str(uuid.uuid4())
    th_codex = str(uuid.uuid4())
    run_codex = str(uuid.uuid4())

    base_db = tmp_path / "base_w8jb.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    with engine.begin() as conn:
        conn.execute(
            text("INSERT INTO users (id, email, is_active, role, created_at) VALUES (1, 'owner@test.local', 1, 'ADMIN', :t)"),
            {"t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO device_tokens (id, owner_id, device_id, token_hash, created_at) VALUES ('tok-w8jb', 1, 'dev-1', 'h-w8jb', :t)"
            ),
            {"t": t_past},
        )
        # 1. Helm session (idle + owned control -> quiescent + claimable)
        conn.execute(
            text(
                "INSERT INTO live_sessions (session_id, owner_id, provider, device_id, machine_id, state, started_at, last_seen_at, updated_at) "
                "VALUES (:s, '1', 'claude', 'dev-1', 'dev-1', 'active', :t, :t, :t)"
            ),
            {"s": sid_helm, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, project, device_id, cwd, primary_thread_id, "
                "hidden_from_default_timeline, user_hidden_from_timeline, started_at, last_activity_at, updated_at) "
                "VALUES (:s, 'claude', 'mac', 'zerg', 'dev-1', '/tmp/w', :th, 0, 0, :t, :t, :t)"
            ),
            {"s": sid_helm, "th": th_helm, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads (id, session_id, provider, is_primary, device_id, cwd, branch_kind, created_at, updated_at) "
                "VALUES (:th, :s, 'claude', 1, 'dev-1', '/tmp/w', 'root', :t, :t)"
            ),
            {"th": th_helm, "s": sid_helm, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_runs (id, thread_id, provider, host_id, cwd, launch_origin, started_at) "
                "VALUES (:r, :th, 'claude', 'dev-1', '/tmp/w', 'longhouse_spawned', :t)"
            ),
            {"r": run_helm, "th": th_helm, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_connections "
                "(id, run_id, control_plane, acquisition_kind, state, device_id, adapter_connection_id, lease_generation, "
                "can_send_input, can_interrupt, can_terminate, can_tail_output, can_resume, "
                "control_source, control_state, control_lease_ttl_ms, control_terminal_attached, control_granted_ops_json, control_observed_at, control_valid_until, "
                "acquired_at, last_health_at) "
                "VALUES (1, :r, 'claude_channel_bridge', 'spawned_control', 'attached', 'dev-1', 'ac-1', 'gen-1', "
                "1, 1, 1, 1, 1, 'claude_channel', 'attached', 600000, 1, :ops, :t, :tf, :t, :t)"
            ),
            {"r": run_helm, "t": t_past, "tf": t_future, "ops": json.dumps(["interrupt", "send_input", "terminate"])},
        )
        act_sources_helm = json.dumps(
            {
                "hook": {
                    "kind": "idle",
                    "raw_kind": "idle",
                    "observed_at": t_start_iso,
                    "valid_until": t_exp_iso,
                    "source_epoch": run_helm,
                    "received_at": t_start_iso,
                    "value": {
                        "authority_class": "provider_runtime",
                        "provider": "claude",
                        "session_id": sid_helm,
                        "run_id": run_helm,
                        "kind": "idle",
                        "raw_kind": "idle",
                        "source": "hook",
                        "observed_at": t_start_iso,
                        "valid_until": t_exp_iso,
                    },
                }
            }
        )
        conn.execute(
            text(
                "INSERT INTO live_session_state "
                "(session_id, updated_commit_seq, activity_kind, activity_raw_kind, activity_run_id, "
                "activity_observed_at, activity_valid_until, activity_sources_json, updated_at) "
                "VALUES (:s, 0, 'idle', 'idle', :r, :t, :tf, :src, :t)"
            ),
            {"s": sid_helm, "r": run_helm, "t": t_past, "tf": t_future, "src": act_sources_helm},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_input_receipts "
                "(id, owner_id, session_id, provider, device_id, text, intent, status, client_request_id, origin, created_at, updated_at) "
                "VALUES (:rid, 1, :s, 'claude', 'dev-1', 'hello helm', 'auto', 'queued', 'cr-helm-1', 'user', :t, :t)"
            ),
            {"rid": rcpt_helm, "s": sid_helm, "t": t_past},
        )

        # 2. Console session with active turn
        conn.execute(
            text(
                "INSERT INTO live_sessions (session_id, owner_id, provider, device_id, machine_id, state, started_at, last_seen_at, updated_at) "
                "VALUES (:s, '1', 'claude', 'dev-1', 'dev-1', 'active', :t, :t, :t)"
            ),
            {"s": sid_console, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, project, device_id, cwd, primary_thread_id, origin_kind, "
                "hidden_from_default_timeline, user_hidden_from_timeline, started_at, last_activity_at, updated_at) "
                "VALUES (:s, 'claude', 'mac', 'zerg', 'dev-1', '/tmp/c', :th, 'console', 0, 0, :t, :t, :t)"
            ),
            {"s": sid_console, "th": th_console, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads (id, session_id, provider, is_primary, device_id, cwd, branch_kind, created_at, updated_at) "
                "VALUES (:th, :s, 'claude', 1, 'dev-1', '/tmp/c', 'root', :t, :t)"
            ),
            {"th": th_console, "s": sid_console, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_input_receipts "
                "(id, owner_id, session_id, provider, device_id, text, intent, status, client_request_id, origin, created_at, updated_at) "
                "VALUES (:rid, 1, :s, 'claude', 'dev-1', 'run console', 'auto', 'delivering', 'cr-con-1', 'user', :t, :t)"
            ),
            {"rid": rcpt_console, "s": sid_console, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_console_turns "
                "(id, session_id, thread_id, receipt_id, state, provider, device_id, cwd, model, created_at, updated_at) "
                "VALUES (:tid, :s, :th, :rid, 'active', 'claude', 'dev-1', '/tmp/c', 'claude-opus-4-6', :t, :t)"
            ),
            {"tid": turn_console, "s": sid_console, "th": th_console, "rid": rcpt_console, "t": t_past},
        )

        # 3. Subagent parent + child + provider facts
        conn.execute(
            text(
                "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, provider_session_id, "
                "environment, project, cwd, started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:sp, 't1', '1', 'dev-1', 'claude', 'native-parent', 'mac', 'zerg', '/tmp/p', :t, :t, 1, :t, :t)"
            ),
            {"sp": sid_parent, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, provider_session_id, "
                "environment, project, cwd, is_subagent, subagent_parent_session_id, subagent_parent_tool_call_id, "
                "user_messages, assistant_messages, tool_calls, summary_title, started_at, last_activity_at, ended_at, "
                "commit_seq, created_at, updated_at) "
                "VALUES (:sc, 't1', '1', 'dev-1', 'claude', 'agent-c1', 'mac', 'zerg', '/tmp/p', 1, :sp, 'tool-1', "
                "1, 2, 3, 'Child Title', :t, :t, :t, 1, :t, :t)"
            ),
            {"sc": sid_child, "sp": sid_parent, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO session_provider_facts (session_id, kind, source_epoch, source_position, at, payload_json, commit_seq, created_at) "
                "VALUES (:sc, 'step.usage', 'ep1', 1, :t, :p1, 1, :t), "
                "(:sc, 'turn.duration', 'ep1', 2, :t, :p2, 1, :t), "
                "(:sp, 'delegation.spawn', 'ep1', 1, :t, :p3, 1, :t)"
            ),
            {
                "sc": sid_child,
                "sp": sid_parent,
                "t": t_past,
                "p1": json.dumps({"input_tokens": 100, "output_tokens": 50, "model": "claude-opus-4-6"}),
                "p2": json.dumps({"duration_ms": 1250}),
                "p3": json.dumps(
                    {
                        "children": [
                            {
                                "provider_session_id": "c1",
                                "parent_tool_call_id": "tool-1",
                                "metadata": {"agent_type": "Explore", "description": "Check repo"},
                            }
                        ]
                    }
                ),
            },
        )

        # 4. Ended managed local launch ready to resume
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, project, device_id, cwd, primary_thread_id, "
                "hidden_from_default_timeline, user_hidden_from_timeline, started_at, last_activity_at, updated_at) "
                "VALUES (:s, 'claude', 'mac', 'zerg', 'dev-1', '/tmp/r', :th, 0, 0, :t, :t, :t)"
            ),
            {"s": sid_resume, "th": th_resume, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads (id, session_id, provider, is_primary, device_id, cwd, branch_kind, created_at, updated_at) "
                "VALUES (:th, :s, 'claude', 1, 'dev-1', '/tmp/r', 'root', :t, :t)"
            ),
            {"th": th_resume, "s": sid_resume, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_thread_aliases (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at) "
                "VALUES (:th, 'claude', 'provider_session_id', 'prov-thread-r1', :t, :t)"
            ),
            {"th": th_resume, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_runs (id, thread_id, provider, host_id, cwd, launch_origin, started_at, ended_at, exit_status) "
                "VALUES (:r, :th, 'claude', 'dev-1', '/tmp/r', 'longhouse_spawned', :t, :t, 'completed')"
            ),
            {"r": run_resume_old, "th": th_resume, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_launch_attempts "
                "(session_id, thread_id, run_id, provider, host_id, owner_id, execution_lifetime, "
                "client_request_id, command_id, state, expires_at, created_at, updated_at) "
                "VALUES (:s, :th, :r, 'claude', 'dev-1', 1, 'live_control', 'orig-req', 'cmd-orig', 'adopted', :tf, :t, :t)"
            ),
            {"s": sid_resume, "th": th_resume, "r": run_resume_old, "t": t_past, "tf": t_future},
        )

        # 5. Sticky-hidden legacy Codex Helm session eligible for visibility repair
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, project, device_id, cwd, primary_thread_id, "
                "hidden_from_default_timeline, user_hidden_from_timeline, started_at, last_activity_at, updated_at) "
                "VALUES (:s, 'codex', 'production', 'zerg', 'dev-1', '/tmp/x', :th, 1, 0, :t, :t, :t)"
            ),
            {"s": sid_codex, "th": th_codex, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_timeline_cards "
                "(session_id, provider, environment, project, device_id, cwd, parser_revision, "
                "hidden_from_default_timeline, user_hidden_from_timeline, started_at, last_activity_at, updated_at) "
                "VALUES (:s, 'codex', 'production', 'zerg', 'dev-1', '/tmp/x', 'v1', 1, 0, :t, :t, :t)"
            ),
            {"s": sid_codex, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads (id, session_id, provider, is_primary, device_id, cwd, branch_kind, hidden_from_default_timeline, created_at, updated_at) "
                "VALUES (:th, :s, 'codex', 1, 'dev-1', '/tmp/x', 'root', 1, :t, :t)"
            ),
            {"th": th_codex, "s": sid_codex, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_runs (id, thread_id, provider, host_id, cwd, launch_origin, started_at) "
                "VALUES (:r, :th, 'codex', 'dev-1', '/tmp/x', 'longhouse_spawned', :t)"
            ),
            {"r": run_codex, "th": th_codex, "t": t_past},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_connections "
                "(id, run_id, control_plane, acquisition_kind, state, device_id, adapter_connection_id, lease_generation, "
                "can_send_input, can_interrupt, can_terminate, can_tail_output, can_resume, "
                "control_source, control_state, control_lease_ttl_ms, control_terminal_attached, control_granted_ops_json, control_observed_at, control_valid_until, "
                "acquired_at, last_health_at) "
                "VALUES (2, :r, 'codex_app_server', 'spawned_control', 'attached', 'dev-1', 'ac-2', 'gen-2', "
                "1, 1, 1, 1, 1, 'codex_app_server', 'attached', 600000, 1, :ops, :t, :tf, :t, :t)"
            ),
            {"r": run_codex, "t": t_past, "tf": t_future, "ops": json.dumps(["interrupt", "send_input", "terminate"])},
        )
    engine.dispose()

    py_db = tmp_path / "py_w8jb.db"
    rs_db = tmp_path / "rs_w8jb.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8jb.sock"
    rs_sock = tmp_path / "rs_w8jb.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8jb-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8jb-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def strip_ts(d: dict) -> dict:
                    out = dict(d)
                    out.pop("observed_at", None)
                    if isinstance(out.get("receipt"), dict):
                        out["receipt"] = {k: v for k, v in out["receipt"].items() if k != "updated_at"}
                    return out

                # 1. session.input.activity.read.v2
                py_a, rs_a = await call_both(
                    "session.input.activity.read.v2",
                    {"session_id": sid_helm, "owner_id": 1},
                )
                assert strip_ts(py_a) == strip_ts(rs_a)
                assert rs_a["found"] is True and rs_a["activity_state"] == "quiescent"

                py_am, rs_am = await call_both(
                    "session.input.activity.read.v2",
                    {"session_id": sid_helm, "owner_id": 99},
                )
                assert strip_ts(py_am) == strip_ts(rs_am)
                assert rs_am["found"] is False

                # 2. session.console.turn.current.v2
                py_ct, rs_ct = await call_both(
                    "session.console.turn.current.v2",
                    {"session_id": sid_console, "owner_id": 1},
                )
                assert py_ct == rs_ct
                assert rs_ct["found"] is True and rs_ct["turn"]["turn_id"] == turn_console

                # 3. session.subagents.list.v2
                py_sub, rs_sub = await call_both(
                    "session.subagents.list.v2",
                    {"session_id": sid_parent, "owner_id": "1", "limit": 50},
                )
                assert py_sub == rs_sub
                assert rs_sub["found"] is True and len(rs_sub["children"]) == 1
                assert rs_sub["children"][0]["total_tokens"] == 150
                assert rs_sub["children"][0]["duration_ms"] == 1250
                assert rs_sub["children"][0]["context_window"] == 1_000_000
                assert len(rs_sub["child_references"]) == 1

                # 4. session.input.claim.v2 (claim + exact replay + queue empty)
                py_c1, rs_c1 = await call_both(
                    "session.input.claim.v2",
                    {"session_id": sid_helm, "delivery_request_id": "deliv-1"},
                )
                assert strip_ts(py_c1) == strip_ts(rs_c1)
                assert rs_c1["claimed"] is True and rs_c1["exact_replay"] is False, f"unexpected: {rs_c1}"

                py_c2, rs_c2 = await call_both(
                    "session.input.claim.v2",
                    {"session_id": sid_helm, "delivery_request_id": "deliv-1"},
                )
                assert strip_ts(py_c2) == strip_ts(rs_c2)
                assert rs_c2["claimed"] is True and rs_c2["exact_replay"] is True

                py_c3, rs_c3 = await call_both(
                    "session.input.claim.v2",
                    {"session_id": sid_helm, "delivery_request_id": "deliv-2"},
                )
                assert py_c3 == rs_c3
                assert rs_c3["claimed"] is False and rs_c3["reason"] == "queue_empty"

                # 5. session.launch.local.resume.v2 (create + exact replay)
                attempt_id = str(uuid.uuid4())
                resume_params = {
                    "resume": {
                        "owner_id": 1,
                        "session_id": sid_resume,
                        "provider": "claude",
                        "provider_thread_id": "prov-thread-r1",
                        "device_id": "dev-1",
                        "cwd": "/tmp/r",
                        "launch_actor": "human_shell",
                        "launch_surface": "terminal",
                        "environment": "mac",
                        "origin_kind": None,
                        "hidden_from_default_timeline": 0,
                        "resume_attempt_id": attempt_id,
                        "started_at": t_start_iso,
                        "expires_at": t_exp_iso,
                    }
                }
                py_res1, rs_res1 = await call_both("session.launch.local.resume.v2", resume_params)
                assert py_res1 == rs_res1
                assert rs_res1["created"] is True and rs_res1["exact_replay"] is False

                py_res2, rs_res2 = await call_both("session.launch.local.resume.v2", resume_params)
                assert py_res2 == rs_res2
                assert rs_res2["created"] is False and rs_res2["exact_replay"] is True

                # 6. session.repair.codex_launch_visibility.v2 (dry_run -> bad fp -> apply -> re-check)
                py_d1, rs_d1 = await call_both(
                    "session.repair.codex_launch_visibility.v2",
                    {"session_id": sid_codex, "dry_run": True, "expected_fingerprint": None},
                )
                assert py_d1 == rs_d1
                assert rs_d1["eligible"] is True and rs_d1["applied"] is False
                fp = rs_d1["expected_fingerprint"]

                py_bad, rs_bad = await call_both(
                    "session.repair.codex_launch_visibility.v2",
                    {"session_id": sid_codex, "dry_run": False, "expected_fingerprint": "0" * 64},
                )
                assert py_bad == rs_bad
                assert rs_bad["eligible"] is False and rs_bad["refusals"] == ["compare_and_set_failed"]

                py_app, rs_app = await call_both(
                    "session.repair.codex_launch_visibility.v2",
                    {"session_id": sid_codex, "dry_run": False, "expected_fingerprint": fp},
                )
                assert py_app == rs_app
                assert rs_app["applied"] is True and rs_app["eligible"] is True

                py_d2, rs_d2 = await call_both(
                    "session.repair.codex_launch_visibility.v2",
                    {"session_id": sid_codex, "dry_run": True, "expected_fingerprint": None},
                )
                assert py_d2 == rs_d2
                assert rs_d2["eligible"] is False
            finally:
                await py_daemon.close()

        asyncio.run(run_scenario())
    finally:
        rs_proc.terminate()
        try:
            rs_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            rs_proc.kill()


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd binary not built")
def test_rust_catalog_writer_timeline_w8jc_parity(tmp_path: Path):
    """Cross-language golden parity for Slice 2b-W8j-c (3 RPCs):
    - session.timeline.list.v2 (page, canonical w/ state heads, targeted session_ids)
    - session.titles.search.v2 (multi-term search, empty punctuation, device filter)
    - machine.activity.summary.v2 (local-day bucketing, top_projects, open_candidates)
    """
    import json
    import uuid

    from sqlalchemy import text

    now = datetime.now(UTC).replace(microsecond=0)
    t_recent = (now - timedelta(minutes=2)).strftime("%Y-%m-%d %H:%M:%S")
    t_older = (now - timedelta(hours=3)).strftime("%Y-%m-%d %H:%M:%S")
    t_future = (now + timedelta(minutes=10)).strftime("%Y-%m-%d %H:%M:%S")
    t_recent_iso = (now - timedelta(minutes=2)).isoformat()
    t_future_iso = (now + timedelta(minutes=10)).isoformat()

    sid_open = str(uuid.uuid4())
    th_open = str(uuid.uuid4())
    run_open = str(uuid.uuid4())

    sid_hist = str(uuid.uuid4())
    sid_test = str(uuid.uuid4())
    sid_hidden = str(uuid.uuid4())

    base_db = tmp_path / "base_w8jc.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    with engine.begin() as conn:
        conn.execute(
            text("INSERT INTO users (id, email, is_active, role, created_at) VALUES (1, 'owner@test.local', 1, 'ADMIN', :t)"),
            {"t": t_older},
        )
        # 1. Open storage session (older activity, but active working state -> must rank FIRST)
        conn.execute(
            text(
                "INSERT INTO live_sessions (session_id, owner_id, provider, device_id, machine_id, state, started_at, last_seen_at, updated_at) "
                "VALUES (:s, '1', 'claude', 'cinder', 'cinder', 'active', :t, :t, :t)"
            ),
            {"s": sid_open, "t": t_older},
        )
        conn.execute(
            text(
                "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, environment, project, cwd, "
                "user_messages, assistant_messages, tool_calls, summary_title, hidden_from_default_timeline, user_hidden_from_timeline, "
                "started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:s, 't1', '1', 'cinder', 'claude', 'mac', 'zerg', '/tmp/w', 2, 2, 1, 'Rust Catalogd Migration', 0, 0, :t, :t, 1, :t, :t)"
            ),
            {"s": sid_open, "t": t_older},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_catalog (session_id, provider, environment, project, device_id, cwd, primary_thread_id, "
                "hidden_from_default_timeline, user_hidden_from_timeline, started_at, last_activity_at, updated_at) "
                "VALUES (:s, 'claude', 'mac', 'zerg', 'cinder', '/tmp/w', :th, 0, 0, :t, :t, :t)"
            ),
            {"s": sid_open, "th": th_open, "t": t_older},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads (id, session_id, provider, is_primary, device_id, cwd, branch_kind, created_at, updated_at) "
                "VALUES (:th, :s, 'claude', 1, 'cinder', '/tmp/w', 'root', :t, :t)"
            ),
            {"th": th_open, "s": sid_open, "t": t_older},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_runs (id, thread_id, provider, host_id, cwd, launch_origin, started_at) "
                "VALUES (:r, :th, 'claude', 'cinder', '/tmp/w', 'longhouse_spawned', :t)"
            ),
            {"r": run_open, "th": th_open, "t": t_older},
        )
        act_src = json.dumps(
            {
                "hook": {
                    "kind": "thinking",
                    "raw_kind": "thinking",
                    "observed_at": t_recent_iso,
                    "valid_until": t_future_iso,
                    "source_epoch": run_open,
                    "received_at": t_recent_iso,
                    "value": {
                        "authority_class": "provider_runtime",
                        "provider": "claude",
                        "session_id": sid_open,
                        "run_id": run_open,
                        "kind": "thinking",
                        "raw_kind": "thinking",
                        "source": "hook",
                        "observed_at": t_recent_iso,
                        "valid_until": t_future_iso,
                    },
                }
            }
        )
        conn.execute(
            text(
                "INSERT INTO live_session_state (session_id, updated_commit_seq, activity_kind, activity_raw_kind, activity_run_id, "
                "activity_observed_at, activity_valid_until, activity_sources_json, updated_at) "
                "VALUES (:s, 0, 'thinking', 'thinking', :r, :t, :tf, :src, :t)"
            ),
            {"s": sid_open, "r": run_open, "t": t_recent, "tf": t_future, "src": act_src},
        )

        # 2. Recent history session on second machine
        conn.execute(
            text(
                "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, environment, project, cwd, "
                "user_messages, assistant_messages, tool_calls, summary_title, hidden_from_default_timeline, user_hidden_from_timeline, "
                "started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:s, 't1', '1', 'cube-ws', 'codex', 'linux', 'alpha', '/home/d/a', 3, 3, 0, 'Rust Searchd Benchmarks', 0, 0, :t, :t, 1, :t, :t)"
            ),
            {"s": sid_hist, "t": t_recent},
        )
        # 3. Test session (excluded unless include_test=True)
        conn.execute(
            text(
                "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, environment, project, cwd, "
                "user_messages, assistant_messages, tool_calls, summary_title, hidden_from_default_timeline, user_hidden_from_timeline, "
                "started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:s, 't1', '1', 'cinder', 'claude', 'test', 'zerg', '/tmp/t', 1, 1, 0, 'Test Rust Run', 1, 0, :t, :t, 1, :t, :t)"
            ),
            {"s": sid_test, "t": t_recent},
        )
        # 4. User-hidden session (excluded unless include_hidden=True)
        conn.execute(
            text(
                "INSERT INTO sessions (session_id, tenant_id, owner_id, machine_id, provider, environment, project, cwd, "
                "user_messages, assistant_messages, tool_calls, summary_title, hidden_from_default_timeline, user_hidden_from_timeline, "
                "started_at, last_activity_at, commit_seq, created_at, updated_at) "
                "VALUES (:s, 't1', '1', 'cinder', 'claude', 'mac', 'zerg', '/tmp/h', 1, 1, 0, 'Hidden Rust Note', 0, 1, :t, :t, 1, :t, :t)"
            ),
            {"s": sid_hidden, "t": t_recent},
        )
    engine.dispose()

    py_db = tmp_path / "py_w8jc.db"
    rs_db = tmp_path / "rs_w8jc.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = tmp_path / "py_w8jc.sock"
    rs_sock = tmp_path / "rs_w8jc.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8jc-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8jc-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def strip_obs(d: dict) -> dict:
                    out = dict(d)
                    out.pop("observed_at", None)
                    return out

                # 1. session.timeline.list.v2 (canonical w/ state heads)
                base_tl = {
                    "project": None,
                    "provider": None,
                    "environment": None,
                    "include_test": False,
                    "hide_autonomous": True,
                    "include_automation": False,
                    "include_hidden": False,
                    "device_id": None,
                    "days_back": 14,
                    "limit": 20,
                    "offset": 0,
                    "owner_id": 1,
                    "include_state_heads": True,
                }
                py_tl, rs_tl = await call_both("session.timeline.list.v2", base_tl)
                assert strip_obs(py_tl) == strip_obs(rs_tl)
                assert rs_tl["total"] == 2
                # Open session must rank ahead of newer history session
                assert [r["facts"]["catalog"]["session_id"] for r in rs_tl["rows"]] == [sid_open, sid_hist]

                # Targeted session_ids
                py_tlt, rs_tlt = await call_both(
                    "session.timeline.list.v2",
                    {**base_tl, "session_ids": [sid_hist]},
                )
                assert strip_obs(py_tlt) == strip_obs(rs_tlt)
                assert rs_tlt["total"] == 1

                # 2. session.titles.search.v2
                py_ts, rs_ts = await call_both(
                    "session.titles.search.v2",
                    {
                        "owner_id": 1,
                        "query": "rust catalogd",
                        "project": None,
                        "provider": None,
                        "environment": None,
                        "device_id": None,
                        "include_test": False,
                        "include_automation": False,
                        "days_back": 30,
                        "limit": 10,
                    },
                )
                assert py_ts == rs_ts
                assert [m["session_id"] for m in rs_ts["matches"]] == [sid_open]

                py_ts_empty, rs_ts_empty = await call_both(
                    "session.titles.search.v2",
                    {
                        "owner_id": 1,
                        "query": "   ---   ",
                        "project": None,
                        "provider": None,
                        "environment": None,
                        "include_test": False,
                        "include_automation": False,
                        "days_back": 30,
                        "limit": 10,
                    },
                )
                assert py_ts_empty == rs_ts_empty == {"matches": []}

                # 3. machine.activity.summary.v2
                py_ma, rs_ma = await call_both(
                    "machine.activity.summary.v2",
                    {"owner_id": 1, "days_back": 7, "utc_offset_minutes": -300},
                )
                assert strip_obs(py_ma) == strip_obs(rs_ma)
                assert len(rs_ma["machines"]) == 2
                cinder_m = next(m for m in rs_ma["machines"] if m["device_id"] == "cinder")
                assert cinder_m["open_candidates"] == 1
                assert cinder_m["open_session_ids"] == [sid_open]
            finally:
                await py_daemon.close()

        asyncio.run(run_scenario())
    finally:
        rs_proc.terminate()
        try:
            rs_proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            rs_proc.kill()


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd binary not built")
def test_rust_catalog_writer_render_repair_w8ka_parity(tmp_path: Path) -> None:
    """Phase 2b-W8k-a: storage.render.host_commit.v2,
    storage.session.semantic_projection.repair.v2, and
    storage.session.render_generation.restore.v2."""
    import hashlib
    import sqlite3
    from tests_lite.test_catalogd_storage_v2 import _epoch_params, _raw_params, _render_manifest

    base_db = tmp_path / "base_w8ka.db"
    sock_dir = Path("/tmp") / f"lhcd-w8ka-{uuid4().hex[:8]}"
    sock_dir.mkdir(mode=0o700)
    seed_sock = sock_dir / "s.sock"

    now = datetime(2026, 12, 12, 4, 30, 0, tzinfo=UTC)
    epoch_1 = uuid4()
    sid_1 = uuid4()
    gen_1 = uuid4()
    gen_host = uuid4()
    gen_host_empty = uuid4()

    # Session 2 for restore: legacy generation superseded by native, then native superseded by replacement_session
    epoch_leg = uuid4()
    epoch_nat = uuid4()
    epoch_rep = uuid4()
    sid_2 = uuid4()
    sid_2_rep = uuid4()
    gen_leg = uuid4()
    gen_nat = uuid4()
    gen_rep = uuid4()

    async def seed_base() -> tuple[str, dict]:
        daemon = CatalogDaemon(
            database_path=base_db,
            socket_path=seed_sock,
            checkpoint_interval_seconds=0.0,
            runtime_boot_id="boot-w8ka-seed",
        )
        await daemon.start()
        client = CatalogClient(seed_sock)
        try:
            # Seed session 1 with 1 raw envelope + 1 render object in gen_1
            await client.call(
                "storage.source_epoch.open.v2",
                _epoch_params(epoch=epoch_1, opened_at=now + timedelta(seconds=1), provider="claude"),
            )
            raw_1 = _raw_params(
                epoch=epoch_1,
                session_id=sid_1,
                start=0,
                end=12,
                records=(b'{"type":"user","text":"hello"}\n',),
                sealed_at=now + timedelta(seconds=1),
                provider="claude",
            )
            rm_1 = _render_manifest(gen_1, seed=b"s1-render-1", position=0, source_epoch=epoch_1, provider="claude")
            raw_1.update(render_state="ready", render_manifest=rm_1, projectors=["search-v2"])
            await client.call("storage.raw_object.commit.v2", raw_1)
            env_1 = raw_1["envelope_id"]

            # Seed session 2 for render_generation.restore:
            # First commit a legacy (non-native) envelope + gen_leg, then a native replacement + gen_rep
            raw_leg = _raw_params(
                epoch=epoch_leg,
                session_id=sid_2,
                start=0,
                end=10,
                records=(b'{"type":"user","text":"legacy"}\n',),
                sealed_at=now + timedelta(seconds=1),
                opaque_source_id="legacy-source-lines",
                provider="claude",
            )
            rm_leg = _render_manifest(
                gen_leg,
                seed=b"s2-legacy-render",
                position=0,
                opaque_source_id="legacy-source-lines",
                source_epoch=epoch_leg,
                provider="claude",
            )
            rm_leg["parser_revision"] = "legacy-normalized-v1"
            raw_leg.update(provenance_kind="legacy_source_lines", render_state="ready", render_manifest=rm_leg, projectors=["search-v2"])
            await client.call("storage.raw_object.commit.v2", raw_leg)

            raw_nat = _raw_params(
                epoch=epoch_nat,
                session_id=sid_2,
                start=0,
                end=10,
                records=(b'{"type":"user","text":"native"}\n',),
                sealed_at=now + timedelta(seconds=2),
                opaque_source_id="history2.jsonl",
                provider="claude",
            )
            rm_nat = _render_manifest(
                gen_nat,
                seed=b"s2-native-render",
                position=0,
                opaque_source_id="history2.jsonl",
                source_epoch=epoch_nat,
                provider="claude",
            )
            raw_nat.update(render_state="ready", render_manifest=rm_nat, projectors=["search-v2"])
            await client.call("storage.raw_object.commit.v2", raw_nat)

            raw_rep = _raw_params(
                epoch=epoch_rep,
                predecessor=epoch_nat,
                session_id=sid_2_rep,
                start=0,
                end=10,
                records=(b'{"type":"user","text":"native"}\n',),
                sealed_at=now + timedelta(seconds=3),
                opaque_source_id="history2.jsonl",
                provider="claude",
            )
            rm_rep = _render_manifest(
                gen_rep,
                seed=b"s2-replacement-render",
                position=0,
                opaque_source_id="history2.jsonl",
                source_epoch=epoch_rep,
                provider="claude",
            )
            raw_rep.update(render_state="ready", render_manifest=rm_rep, projectors=["search-v2"])
            await client.call("storage.raw_object.commit.v2", raw_rep)

            return env_1, rm_1
        finally:
            await client.close()
            await daemon.close()

    env_1, rm_1 = asyncio.run(seed_base())

    py_db = tmp_path / "py_w8ka.db"
    rs_db = tmp_path / "rs_w8ka.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    py_sock = sock_dir / "p.sock"
    rs_sock = sock_dir / "r.sock"
    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8ka-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8ka-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                # 1a. storage.render.host_commit.v2 with empty objects -> does not promote
                py_empty, rs_empty = await call_both(
                    "storage.render.host_commit.v2",
                    {
                        "session_id": str(sid_1),
                        "generation_id": str(gen_host_empty),
                        "parser_revision": "engine-parser-v9",
                        "ordering_revision": "semantic-order-v2",
                        "objects": [],
                        "promote": True,
                    },
                )
                assert py_empty == rs_empty
                assert rs_empty["current"] is False

                # 1b. storage.render.host_commit.v2 covering env_1 -> promotes gen_host
                host_obj_hash = hashlib.sha256(b"host-render-obj-1").hexdigest()
                host_commit_req = {
                    "session_id": str(sid_1),
                    "generation_id": str(gen_host),
                    "parser_revision": "engine-parser-v10",
                    "ordering_revision": "semantic-order-v2",
                    "promote": True,
                    "objects": [
                        {
                            "source_envelope_id": env_1,
                            "object_id": host_obj_hash,
                            "object_hash": host_obj_hash,
                            "payload_hash": hashlib.sha256(b"host-payload-1").hexdigest(),
                            "object_path": f"render/v2/{host_obj_hash[:2]}/{host_obj_hash}.zst",
                            "uncompressed_size": 140,
                            "compressed_size": 95,
                            "event_count": 2,
                            "first_order_key": rm_1["first_order_key"],
                            "last_order_key": rm_1["last_order_key"],
                            "user_messages": 1,
                            "assistant_messages": 1,
                            "tool_calls": 2,
                            "first_user_message_preview": "Host rendered prompt",
                            "first_user_message_title_source": "Host rendered prompt",
                            "last_visible_text_preview": "Host rendered answer",
                            "semantic_projection_version": 1,
                            "abandoned_events": 0,
                            "render_source": "host",
                        }
                    ],
                }
                py_hc, rs_hc = await call_both("storage.render.host_commit.v2", host_commit_req)
                assert py_hc == rs_hc
                assert rs_hc["current"] is True

                # Duplicate replay is idempotent
                py_hc2, rs_hc2 = await call_both("storage.render.host_commit.v2", host_commit_req)
                assert py_hc2 == rs_hc2

                # 2. storage.session.semantic_projection.repair.v2
                repair_req = {
                    "session_id": str(sid_1),
                    "owner_id": "42",
                    "generation_id": str(gen_host),
                    "objects": [
                        {
                            "object_id": host_obj_hash,
                            "event_count": 2,
                            "abandoned_events": 1,
                            "user_messages": 1,
                            "assistant_messages": 1,
                            "tool_calls": 3,
                            "first_user_message_preview": "Repaired prompt preview",
                            "first_user_message_title_source": "Repaired prompt preview",
                            "last_visible_text_preview": "Repaired assistant preview",
                            "semantic_projection_version": 2,
                        }
                    ],
                    "observed_at": (now + timedelta(seconds=10)).isoformat(),
                }
                py_rep, rs_rep = await call_both("storage.session.semantic_projection.repair.v2", repair_req)
                assert py_rep == rs_rep
                assert rs_rep["complete"] is True
                assert rs_rep["session"]["tool_calls"] == 3

                # 3a. storage.session.render_generation.restore.v2 -> restore gen_leg
                restore_req = {
                    "session_id": str(sid_2),
                    "generation_id": str(gen_leg),
                    "observed_at": (now + timedelta(seconds=12)).isoformat(),
                }
                py_res, rs_res = await call_both("storage.session.render_generation.restore.v2", restore_req)
                assert py_res == rs_res
                assert rs_res["changed"] is True

                # 3b. Replay restore -> already_current
                py_res2, rs_res2 = await call_both("storage.session.render_generation.restore.v2", restore_req)
                assert py_res2 == rs_res2
                assert rs_res2["already_current"] is True

                # 3c. Conflict when restoring another generation while current is durable
                for client in (py_client, rs_client):
                    with pytest.raises(CatalogRemoteError) as exc_info:
                        await client.call(
                            "storage.session.render_generation.restore.v2",
                            {
                                "session_id": str(sid_2),
                                "generation_id": str(gen_nat),
                                "observed_at": (now + timedelta(seconds=14)).isoformat(),
                            },
                        )
                    assert exc_info.value.code == "conflict"
                    assert exc_info.value.details == {"reason": "current_generation_still_durable"}

                # Compare final storage.session.read.v2 for both sessions
                for sid in (str(sid_1), str(sid_2)):
                    py_s, rs_s = await call_both("storage.session.read.v2", {"session_id": sid})
                    py_s.pop("observed_at", None)
                    rs_s.pop("observed_at", None)
                    assert py_s == rs_s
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
        shutil.rmtree(sock_dir, ignore_errors=True)


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd binary not built")
def test_rust_catalog_writer_raw_commit_w8kb1_parity(tmp_path: Path) -> None:
    """Phase 2b-W8k-b1: storage.raw_object.commit.v2 (initial commit, exact replay,
    contiguous append + render_append + provider_facts, range_gap conflict,
    predecessor replacement, identity mismatch, and subagent orphan adoption)."""
    import json

    from tests_lite.test_catalogd_storage_v2 import _raw_params
    from tests_lite.test_catalogd_storage_v2 import _render_manifest

    base_db = tmp_path / "base_w8kb1.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    engine.dispose()

    py_db = tmp_path / "py_w8kb1.db"
    rs_db = tmp_path / "rs_w8kb1.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    sock_dir = Path("/tmp") / f"lhcd-w8kb1-{uuid4().hex[:8]}"
    sock_dir.mkdir(mode=0o700)
    py_sock = sock_dir / "p.sock"
    rs_sock = sock_dir / "r.sock"

    now = datetime.now(UTC).replace(microsecond=0)
    epoch_1 = uuid4()
    epoch_rep = uuid4()
    sid_1 = uuid4()
    gen_1 = uuid4()
    gen_rep = uuid4()

    # Child + parent for orphan subagent adoption
    epoch_child = uuid4()
    epoch_parent = uuid4()
    sid_child = uuid4()
    sid_parent = uuid4()
    gen_child = uuid4()
    gen_parent = uuid4()

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8kb1-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8kb1-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                # 1. Initial raw_object.commit with render_manifest + provider_facts + projectors
                raw_1 = _raw_params(
                    epoch=epoch_1,
                    session_id=sid_1,
                    start=0,
                    end=20,
                    records=(b'{"type":"user","text":"first"}\n',),
                    sealed_at=now,
                    provider="codex",
                    provider_session_id="native-codex-1",
                    provider_facts=(
                        {
                            "kind": "turn.end",
                            "at": now.isoformat(),
                            "source_position": 10,
                            "payload": {"outcome": "completed"},
                        },
                    ),
                )
                rm_1 = _render_manifest(gen_1, seed=b"w8kb1-r1", position=0, source_epoch=epoch_1, provider="codex")
                raw_1.update(owner_id="42", render_state="ready", render_manifest=rm_1, projectors=["search-v2"])
                py_1, rs_1 = await call_both("storage.raw_object.commit.v2", raw_1)
                assert py_1 == rs_1
                assert rs_1["created"] is True
                assert rs_1["render_served"] is True
                assert rs_1["render_append"] == "new_transcript"

                # 2. Exact replay -> exact_replay=True, identical receipt
                py_rep, rs_rep = await call_both("storage.raw_object.commit.v2", raw_1)
                assert py_rep == rs_rep
                assert rs_rep["created"] is False and rs_rep["exact_replay"] is True

                # 3. Contiguous append to same epoch -> render_append dict with facts
                raw_2 = _raw_params(
                    epoch=epoch_1,
                    session_id=sid_1,
                    start=20,
                    end=45,
                    records=(b'{"type":"assistant","text":"second"}\n',),
                    sealed_at=now + timedelta(seconds=5),
                    provider="codex",
                    provider_session_id="native-codex-1",
                    provider_facts=(
                        {
                            "kind": "turn.end",
                            "at": (now + timedelta(seconds=5)).isoformat(),
                            "source_position": 30,
                            "payload": {"outcome": "completed"},
                        },
                    ),
                )
                raw_2["epoch_opened_at"] = raw_1["epoch_opened_at"]
                rm_2 = _render_manifest(gen_1, seed=b"w8kb1-r2", position=20, source_epoch=epoch_1, provider="codex")
                raw_2.update(owner_id="42", render_state="ready", render_manifest=rm_2, projectors=["search-v2"])
                py_2, rs_2 = await call_both("storage.raw_object.commit.v2", raw_2)
                assert py_2 == rs_2
                assert isinstance(rs_2["render_append"], dict)
                assert rs_2["render_append"]["generation_id"] == str(gen_1)
                assert len(rs_2["render_append"]["facts"]) == 1

                # 3b. Contiguous append after a >60s idle gap exercises the machine_sleeps lookup
                # (regression test: Rust catalogd previously queried nonexistent `live_machine_sleeps`).
                gap_ts_us = 1_700_000_120_000_000
                gap_key = json.dumps(
                    [gap_ts_us, "cinder", "codex", "history.jsonl", str(epoch_1), 45, 0],
                    separators=(",", ":"),
                )
                raw_3 = _raw_params(
                    epoch=epoch_1,
                    session_id=sid_1,
                    start=45,
                    end=70,
                    records=(b'{"type":"assistant","text":"after-gap"}\n',),
                    sealed_at=now + timedelta(seconds=120),
                    provider="codex",
                    provider_session_id="native-codex-1",
                )
                raw_3["epoch_opened_at"] = raw_1["epoch_opened_at"]
                rm_3 = _render_manifest(gen_1, seed=b"w8kb1-r3", position=45, source_epoch=epoch_1, provider="codex")
                rm_3["first_order_key"] = gap_key
                rm_3["last_order_key"] = gap_key
                raw_3.update(owner_id="42", render_state="ready", render_manifest=rm_3, projectors=["search-v2"])
                py_3, rs_3 = await call_both("storage.raw_object.commit.v2", raw_3)
                assert py_3 == rs_3
                assert isinstance(rs_3["render_append"], dict)

                # 3c. Same >60s gap with an overlapping machine_sleeps row -> render_append="machine_slept"
                sleep_start = datetime.fromtimestamp(1_700_000_150, tz=UTC)
                sleep_end = datetime.fromtimestamp(1_700_000_210, tz=UTC)
                py_slp, rs_slp = await call_both(
                    "machine.sleeps.record.v2",
                    {
                        "owner_id": 42,
                        "device_id": "cinder",
                        "received_at": now.isoformat(),
                        "sleeps": [{"slept_at": sleep_start.isoformat(), "woke_at": sleep_end.isoformat()}],
                    },
                )
                assert py_slp == rs_slp
                after_sleep_key = json.dumps(
                    [1_700_000_240_000_000, "cinder", "codex", "history.jsonl", str(epoch_1), 70, 0],
                    separators=(",", ":"),
                )
                raw_4 = _raw_params(
                    epoch=epoch_1,
                    session_id=sid_1,
                    start=70,
                    end=95,
                    records=(b'{"type":"assistant","text":"after-sleep"}\n',),
                    sealed_at=now + timedelta(seconds=240),
                    provider="codex",
                    provider_session_id="native-codex-1",
                )
                raw_4["epoch_opened_at"] = raw_1["epoch_opened_at"]
                rm_4 = _render_manifest(gen_1, seed=b"w8kb1-r4", position=70, source_epoch=epoch_1, provider="codex")
                rm_4["first_order_key"] = after_sleep_key
                rm_4["last_order_key"] = after_sleep_key
                raw_4.update(owner_id="42", render_state="ready", render_manifest=rm_4, projectors=["search-v2"])
                py_4, rs_4 = await call_both("storage.raw_object.commit.v2", raw_4)
                assert py_4 == rs_4
                assert rs_4["render_append"] == "machine_slept"

                # 4. Range gap conflict
                raw_gap = _raw_params(
                    epoch=epoch_1,
                    session_id=sid_1,
                    start=100,
                    end=120,
                    records=(b'{"type":"user","text":"gap"}\n',),
                    sealed_at=now + timedelta(seconds=8),
                    provider="codex",
                )
                raw_gap["epoch_opened_at"] = raw_1["epoch_opened_at"]
                raw_gap.update(owner_id="42", render_state="pending", render_manifest=None, projectors=[])
                for client in (py_client, rs_client):
                    with pytest.raises(CatalogRemoteError) as exc_info:
                        await client.call("storage.raw_object.commit.v2", raw_gap)
                    assert exc_info.value.code == "source_epoch_conflict"
                    assert exc_info.value.details["reason"] == "range_gap"

                # 5. Identity mismatch
                raw_bad = dict(raw_gap)
                raw_bad["envelope_id"] = "0" * 64
                for client in (py_client, rs_client):
                    with pytest.raises(CatalogRemoteError) as exc_info:
                        await client.call("storage.raw_object.commit.v2", raw_bad)
                    assert exc_info.value.code == "invalid_request"

                # 6. Predecessor replacement epoch
                raw_replace = _raw_params(
                    epoch=epoch_rep,
                    predecessor=epoch_1,
                    session_id=sid_1,
                    start=0,
                    end=30,
                    records=(b'{"type":"user","text":"replaced"}\n',),
                    sealed_at=now + timedelta(seconds=12),
                    provider="codex",
                    provider_session_id="native-codex-1",
                )
                rm_rep = _render_manifest(gen_rep, seed=b"w8kb1-rep", position=0, source_epoch=epoch_rep, provider="codex")
                rm_rep["parser_revision"] = "engine-parser-v3"
                raw_replace.update(owner_id="42", render_state="ready", render_manifest=rm_rep, projectors=["search-v2"])
                py_rpl, rs_rpl = await call_both("storage.raw_object.commit.v2", raw_replace)
                assert py_rpl == rs_rpl
                assert rs_rpl["render_append"] == "new_transcript"

                # 7. Subagent child ships before parent, then parent ships and adopts orphan child
                raw_ch = _raw_params(
                    epoch=epoch_child,
                    session_id=sid_child,
                    start=0,
                    end=15,
                    records=(b'{"type":"user","text":"subtask"}\n',),
                    sealed_at=now + timedelta(seconds=15),
                    opaque_source_id="child.jsonl",
                    provider="codex",
                    subagent={"is_subagent": True, "parent_provider_session_id": "native-parent-99"},
                )
                rm_ch = _render_manifest(
                    gen_child,
                    seed=b"w8kb1-ch",
                    position=0,
                    opaque_source_id="child.jsonl",
                    source_epoch=epoch_child,
                    provider="codex",
                )
                raw_ch.update(owner_id="42", render_state="ready", render_manifest=rm_ch, projectors=["search-v2"])
                py_ch, rs_ch = await call_both("storage.raw_object.commit.v2", raw_ch)
                assert py_ch == rs_ch

                raw_par = _raw_params(
                    epoch=epoch_parent,
                    session_id=sid_parent,
                    start=0,
                    end=15,
                    records=(b'{"type":"user","text":"parent"}\n',),
                    sealed_at=now + timedelta(seconds=16),
                    opaque_source_id="parent.jsonl",
                    provider="codex",
                    provider_session_id="native-parent-99",
                )
                rm_par = _render_manifest(
                    gen_parent,
                    seed=b"w8kb1-par",
                    position=0,
                    opaque_source_id="parent.jsonl",
                    source_epoch=epoch_parent,
                    provider="codex",
                )
                raw_par.update(owner_id="42", render_state="ready", render_manifest=rm_par, projectors=["search-v2"])
                py_par, rs_par = await call_both("storage.raw_object.commit.v2", raw_par)
                assert py_par == rs_par

                # Compare final storage.session.read.v2 for all 3 sessions
                for sid in (str(sid_1), str(sid_child), str(sid_parent)):
                    py_s, rs_s = await call_both("storage.session.read.v2", {"session_id": sid})
                    for d in (py_s, rs_s):
                        d.pop("observed_at", None)
                        if isinstance(d.get("session"), dict):
                            d["session"].pop("updated_at", None)
                            d["session"].pop("created_at", None)
                    assert py_s == rs_s
                    if sid == str(sid_child):
                        assert rs_s["session"]["subagent_parent_session_id"] == str(sid_parent)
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
        shutil.rmtree(sock_dir, ignore_errors=True)


@pytest.mark.skipif(not RUST_CATALOGD_BIN.exists(), reason="Rust longhouse-catalogd binary not built")
def test_rust_catalog_writer_heartbeat_w8kb2a_parity(tmp_path: Path) -> None:
    """Phase 2b-W8k-b2-a: machine.heartbeat.apply.v2 (stamp insert, managed lease
    upsert & missing reconciliation, schema-v3 shadow reducer for activity/control/continuation,
    exact replay, and idempotency conflict)."""
    import hashlib
    import json
    import sqlite3
    from zerg.machine_evidence import canonical_evidence_hash

    base_db = tmp_path / "base_w8kb2a.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)
    engine.dispose()

    now = datetime.now(UTC).replace(microsecond=0)
    now_naive = now.replace(tzinfo=None).isoformat(sep=" ")
    now_iso = now.isoformat().replace("+00:00", "Z")
    valid_iso = (now + timedelta(minutes=10)).isoformat().replace("+00:00", "Z")

    sid = str(uuid4())
    tid = str(uuid4())
    rid = str(uuid4())
    conn_uuid = str(uuid4())
    lease_gen = str(uuid4())

    c = sqlite3.connect(str(base_db))
    try:
        c.execute(
            """INSERT INTO live_session_catalog (
                session_id, provider, environment, project, device_id, device_name,
                cwd, started_at, last_activity_at, user_messages, assistant_messages, tool_calls,
                primary_thread_id, origin_kind, created_at, updated_at
            ) VALUES (?, 'claude', 'development', 'zerg', 'cinder', 'cinder',
                      '/repo/zerg', ?, ?, 1, 1, 0, ?, 'helm', ?, ?)""",
            (sid, now_naive, now_naive, tid, now_naive, now_naive),
        )
        c.execute(
            """INSERT INTO live_session_threads (
                id, session_id, provider, device_id, cwd, branch_kind, is_primary, created_at, updated_at
            ) VALUES (?, ?, 'claude', 'cinder', '/repo/zerg', 'root', 1, ?, ?)""",
            (tid, sid, now_naive, now_naive),
        )
        c.execute(
            """INSERT INTO live_session_runs (
                id, thread_id, provider, host_id, started_at
            ) VALUES (?, ?, 'claude', 'cinder', ?)""",
            (rid, tid, now_naive),
        )
        c.execute(
            """INSERT INTO live_session_connections (
                run_id, control_plane, acquisition_kind, device_id, state,
                can_send_input, can_interrupt, can_terminate, can_tail_output, can_resume,
                acquired_at, last_health_at
            ) VALUES (?, 'claude_channel_bridge', 'managed_launch', 'cinder', 'attached', 1, 1, 1, 0, 0, ?, ?)""",
            (rid, now_naive, now_naive),
        )
        c.commit()
    finally:
        c.close()

    py_db = tmp_path / "py_w8kb2a.db"
    rs_db = tmp_path / "rs_w8kb2a.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    sock_dir = Path("/tmp") / f"lhcd-w8kb2a-{uuid4().hex[:8]}"
    sock_dir.mkdir(mode=0o700)
    py_sock = sock_dir / "p.sock"
    rs_sock = sock_dir / "r.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8kb2a-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8kb2a-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(method: str, params: dict):
                    return (
                        await py_client.call(method, params),
                        await rs_client.call(method, params),
                    )

                def make_hb(received_iso: str, digest: str, spool_pending: int = 0) -> dict:
                    return {
                        "device_id": "cinder",
                        "received_at": received_iso,
                        "version": "0.1.0",
                        "last_ship_at": now_iso,
                        "last_ship_attempt_at": now_iso,
                        "last_ship_result": "ok",
                        "last_ship_latency_ms": 12,
                        "last_ship_http_status": 200,
                        "spool_pending": spool_pending,
                        "spool_dead": 0,
                        "parse_errors_1h": 0,
                        "ship_attempts_1h": 5,
                        "ship_successes_1h": 5,
                        "ship_rate_limited_1h": 0,
                        "ship_server_errors_1h": 0,
                        "ship_payload_rejections_1h": 0,
                        "ship_payload_too_large_1h": 0,
                        "ship_retryable_client_errors_1h": 0,
                        "ship_connect_errors_1h": 0,
                        "ship_latency_p50_ms_1h": 10,
                        "ship_latency_p95_ms_1h": 25,
                        "disk_free_bytes": 10_000_000_000,
                        "is_offline": 0,
                        "raw_json": "{}",
                        "sessions_digest": digest,
                        "sessions_sequence": 1,
                    }

                act_fact = {
                    "authority_class": "provider_runtime",
                    "provider": "claude",
                    "session_id": sid,
                    "run_id": rid,
                    "kind": "running",
                    "raw_kind": "tool_running",
                    "tool_name": "Bash",
                    "source": "claude_hook",
                    "observed_at": now_iso,
                    "valid_until": valid_iso,
                }
                ctrl_fact = {
                    "authority_class": "provider_control",
                    "provider": "claude",
                    "session_id": sid,
                    "run_id": rid,
                    "connection_id": conn_uuid,
                    "lease_generation": lease_gen,
                    "state": "attached",
                    "lease_ttl_ms": 600_000,
                    "terminal_attached": True,
                    "granted_operations": ["interrupt", "send_input", "terminate"],
                    "source": "claude_channel_scan",
                    "observed_at": now_iso,
                }
                cont_fact = {
                    "authority_class": "retained_launch_contract",
                    "provider": "claude",
                    "session_id": sid,
                    "contract_state": "valid",
                    "provider_session_id": "native-claude-hb-1",
                    "cwd": "/repo/zerg",
                    "unavailable_reason": None,
                    "source": "claude_channel_scan",
                    "observed_at": now_iso,
                    "valid_until": valid_iso,
                }
                evidence = {
                    "schema_version": 3,
                    "activity": [act_fact],
                    "control": [ctrl_fact],
                    "continuation": [cont_fact],
                    "identities": [
                        {
                            "fact_family": "activity",
                            "fact_index": 0,
                            "subject_key": f"run:{rid}",
                            "source": "claude_hook",
                            "source_epoch": rid,
                            "source_seq": None,
                            "sequenced": False,
                            "dedupe_key": hashlib.sha256(b"act-0").hexdigest(),
                            "evidence_hash": canonical_evidence_hash(act_fact),
                        },
                        {
                            "fact_family": "control",
                            "fact_index": 0,
                            "subject_key": f"connection:{conn_uuid}:{lease_gen}",
                            "source": "claude_channel_scan",
                            "source_epoch": rid,
                            "source_seq": None,
                            "sequenced": False,
                            "dedupe_key": hashlib.sha256(b"ctrl-0").hexdigest(),
                            "evidence_hash": canonical_evidence_hash(ctrl_fact),
                        },
                        {
                            "fact_family": "continuation",
                            "fact_index": 0,
                            "subject_key": f"resume:{sid}",
                            "source": "claude_channel_scan",
                            "source_epoch": rid,
                            "source_seq": None,
                            "sequenced": False,
                            "dedupe_key": hashlib.sha256(b"cont-0").hexdigest(),
                            "evidence_hash": canonical_evidence_hash(cont_fact),
                        },
                    ],
                }

                hb_req_1 = {
                    "heartbeat": make_hb(now_iso, "digest-1"),
                    "managed_leases": [
                        {
                            "session_id": sid,
                            "provider": "claude",
                            "machine_id": "cinder-mac",
                            "sequence": 1,
                            "state": "attached",
                            "bridge_status": "ready",
                            "thread_subscription_status": "subscribed",
                            "observed_at": now_iso,
                            "lease_ttl_ms": 900_000,
                        }
                    ],
                    "managed_leases_present": True,
                    "owner_id": 1,
                    "machine_evidence": evidence,
                }

                # 1. Initial heartbeat with lease + schema-v3 evidence
                py_1, rs_1 = await call_both("machine.heartbeat.apply.v2", hb_req_1)
                assert py_1 == rs_1
                assert rs_1["exact_replay"] is False
                assert rs_1["shadow_reducer"]["status"] == "applied"
                assert rs_1["shadow_reducer"]["identity_binding"]["bound"] == 1
                assert rs_1["shadow_reducer"]["changed_heads"] == 3

                # 2. Exact replay -> exact_replay=True
                py_rep, rs_rep = await call_both("machine.heartbeat.apply.v2", hb_req_1)
                assert py_rep == rs_rep
                assert rs_rep["exact_replay"] is True

                # 3. Idempotency conflict
                bad_req = json.loads(json.dumps(hb_req_1))
                bad_req["heartbeat"]["spool_pending"] = 99
                for client in (py_client, rs_client):
                    with pytest.raises(CatalogRemoteError) as exc_info:
                        await client.call("machine.heartbeat.apply.v2", bad_req)
                    assert exc_info.value.code == "conflict"
                    assert exc_info.value.details == {"reason": "idempotency_conflict"}

                # 4. Second heartbeat with empty managed_leases -> marks missing + previous_sessions_digest
                t2_iso = (now + timedelta(seconds=60)).isoformat().replace("+00:00", "Z")
                hb_req_2 = {
                    "heartbeat": make_hb(t2_iso, "digest-2"),
                    "managed_leases": [],
                    "managed_leases_present": True,
                    "owner_id": 1,
                    "machine_evidence": None,
                }
                py_2, rs_2 = await call_both("machine.heartbeat.apply.v2", hb_req_2)
                assert py_2 == rs_2
                assert rs_2["previous_sessions_digest"] == "digest-1"
                assert rs_2["touched_session_ids"] == [sid]

                # 5. Compare resulting DB state across tables
                def snap(db_path: Path) -> dict:
                    conn = sqlite3.connect(str(db_path))
                    try:
                        leases = conn.execute(
                            "SELECT session_id, provider, device_id, state FROM live_control_leases ORDER BY session_id"
                        ).fetchall()
                        live_s = conn.execute(
                            "SELECT session_id, provider, device_id, state FROM live_sessions ORDER BY session_id"
                        ).fetchall()
                        st = conn.execute(
                            "SELECT session_id, activity_run_id, activity_kind, activity_tool FROM live_session_state ORDER BY session_id"
                        ).fetchall()
                        rc = conn.execute(
                            "SELECT session_id, contract_state, provider_session_id, cwd FROM live_resume_contracts ORDER BY session_id"
                        ).fetchall()
                        conns = conn.execute(
                            "SELECT run_id, adapter_connection_id, lease_generation, control_state, state FROM live_session_connections ORDER BY id"
                        ).fetchall()
                        return {"leases": leases, "live_s": live_s, "st": st, "rc": rc, "conns": conns}
                    finally:
                        conn.close()

                assert snap(py_db) == snap(rs_db)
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
        shutil.rmtree(sock_dir, ignore_errors=True)


def test_rust_catalog_writer_runtime_w8kb2b_parity(tmp_path: Path):
    """Golden parity for Slice 2b-W8k-b2-b (the 158th and final catalogd RPC):
    `session.runtime.apply.v2` covering phase_signal, status_assertion,
    binding_signal, progress_signal + live preview + CWD/branch, pause_request /
    pause_resolution, delegation_signal + runtime_meta, and terminal_signal
    settling a Console turn.
    """
    if not RUST_CATALOGD_BIN.exists():
        pytest.skip(f"longhouse-catalogd binary missing at {RUST_CATALOGD_BIN}")

    import asyncio
    import json
    import shutil
    import sqlite3
    from datetime import UTC, datetime, timedelta
    from uuid import uuid4

    from sqlalchemy import text
    from zerg.catalogd.client import CatalogClient
    from zerg.catalogd.schema import create_catalog_engine, initialize_catalog_schema
    from zerg.catalogd.server import CatalogDaemon

    base_db = tmp_path / "base_w8kb2b.db"
    engine = create_catalog_engine(base_db)
    initialize_catalog_schema(engine)

    now = datetime.now(UTC).replace(microsecond=0)
    now_str = now.strftime("%Y-%m-%d %H:%M:%S.000000")
    sid = str(uuid4())
    tid = str(uuid4())
    rid = str(uuid4())
    turn_id = str(uuid4())
    receipt_id = str(uuid4())
    rk = f"claude:{sid}"

    with engine.begin() as conn:
        conn.execute(
            text(
                "INSERT INTO live_session_catalog "
                "(session_id, provider, environment, device_id, cwd, primary_thread_id, origin_kind, "
                "started_at, updated_at, last_activity_at, user_hidden_from_timeline) "
                "VALUES (:sid, 'claude', 'dev', 'dev-rt', '/old/cwd', :tid, 'console', :now, :now, :now, 0)"
            ),
            {"sid": sid, "tid": tid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_timeline_cards "
                "(session_id, provider, environment, device_id, cwd, parser_revision, "
                "started_at, last_activity_at, updated_at) "
                "VALUES (:sid, 'claude', 'dev', 'dev-rt', '/old/cwd', 'v1', :now, :now, :now)"
            ),
            {"sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_threads "
                "(id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) "
                "VALUES (:tid, :sid, 'claude', 'dev-rt', '/old/cwd', 1, :now, :now)"
            ),
            {"tid": tid, "sid": sid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_runs "
                "(id, thread_id, provider, host_id, cwd, launch_origin, started_at) "
                "VALUES (:rid, :tid, 'claude', 'dev-rt', '/old/cwd', 'console_turn', :now)"
            ),
            {"rid": rid, "tid": tid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_session_input_receipts "
                "(id, owner_id, session_id, thread_id, provider, device_id, origin, "
                "client_request_id, intent, status, text, created_at, updated_at) "
                "VALUES (:rec_id, 1, :sid, :tid, 'claude', 'dev-rt', 'user', "
                "'cr-rt-1', 'send', 'delivering', 'hello', :now, :now)"
            ),
            {"rec_id": receipt_id, "sid": sid, "tid": tid, "now": now_str},
        )
        conn.execute(
            text(
                "INSERT INTO live_console_turns "
                "(id, session_id, thread_id, run_id, receipt_id, provider, device_id, cwd, "
                "state, created_at, updated_at) "
                "VALUES (:turn_id, :sid, :tid, :rid, :rec_id, 'claude', 'dev-rt', '/old/cwd', "
                "'active', :now, :now)"
            ),
            {"turn_id": turn_id, "sid": sid, "tid": tid, "rid": rid, "rec_id": receipt_id, "now": now_str},
        )
    engine.dispose()

    py_db = tmp_path / "py_w8kb2b.db"
    rs_db = tmp_path / "rs_w8kb2b.db"
    shutil.copy2(base_db, py_db)
    shutil.copy2(base_db, rs_db)

    sock_dir = Path("/tmp") / f"lhcd-w8kb2b-{uuid4().hex[:8]}"
    sock_dir.mkdir(mode=0o700, exist_ok=True)
    py_sock = sock_dir / "py.sock"
    rs_sock = sock_dir / "rs.sock"

    rs_proc = subprocess.Popen(
        [
            str(RUST_CATALOGD_BIN),
            "--writer",
            "--database",
            str(rs_db),
            "--socket",
            str(rs_sock),
            "--runtime-boot-id",
            "boot-w8kb2b-1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _wait_for_socket(rs_sock, rs_proc)

        async def run_scenario():
            py_daemon = CatalogDaemon(
                database_path=py_db,
                socket_path=py_sock,
                checkpoint_interval_seconds=0.0,
                runtime_boot_id="boot-w8kb2b-1",
            )
            await py_daemon.start()
            py_client = CatalogClient(py_sock)
            rs_client = CatalogClient(rs_sock)
            try:

                async def call_both(events: list[dict]):
                    py_r = await py_client.call("session.runtime.apply.v2", {"events": events})
                    rs_r = await rs_client.call("session.runtime.apply.v2", {"events": events})
                    return py_r, rs_r

                t1 = (now + timedelta(seconds=5)).isoformat().replace("+00:00", "Z")
                t2 = (now + timedelta(seconds=10)).isoformat().replace("+00:00", "Z")
                t3 = (now + timedelta(seconds=15)).isoformat().replace("+00:00", "Z")
                t4 = (now + timedelta(seconds=20)).isoformat().replace("+00:00", "Z")
                t5 = (now + timedelta(seconds=25)).isoformat().replace("+00:00", "Z")
                t6 = (now + timedelta(seconds=30)).isoformat().replace("+00:00", "Z")

                # Batch 1: phase_signal + status_assertion + binding_signal + progress_signal (live preview + cwd/branch)
                batch_1 = [
                    {
                        "runtime_key": rk,
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-rt",
                        "source": "claude_hook",
                        "kind": "phase_signal",
                        "phase": "running",
                        "tool_name": "Bash",
                        "occurred_at": t1,
                        "dedupe_key": "dk-phase-1",
                        "payload": {
                            "cwd": "/new/cwd",
                            "git_branch": "feat/rust",
                            "permission_mode": "acceptEdits",
                            "session_usage": {"context": {"tokens": 4200, "window": 200000, "percent": 2.1}, "cost_usd": 0.05},
                        },
                    },
                    {
                        "runtime_key": rk,
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-rt",
                        "source": "claude_hook",
                        "kind": "status_assertion",
                        "occurred_at": t2,
                        "dedupe_key": "dk-assert-1",
                        "payload": {},
                    },
                    {
                        "runtime_key": rk,
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-rt",
                        "source": "claude_hook",
                        "kind": "binding_signal",
                        "occurred_at": t2,
                        "dedupe_key": "dk-bind-1",
                        "payload": {
                            "provider_session_id": "prov-native-99",
                            "source_path": "/tmp/claude-99.jsonl",
                        },
                    },
                    {
                        "runtime_key": rk,
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-rt",
                        "source": "codex_bridge_live",
                        "kind": "progress_signal",
                        "occurred_at": t3,
                        "dedupe_key": "dk-prog-1",
                        "payload": {
                            "progress_kind": "bridge_live_transcript_delta",
                            "live_text": "Working on it...",
                            "turn_id": "turn-1",
                            "seq": 1,
                        },
                    },
                ]
                py_1, rs_1 = await call_both(batch_1)
                assert py_1 == rs_1

                # Batch 2: pause_request + delegation_signal
                batch_2 = [
                    {
                        "runtime_key": rk,
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-rt",
                        "source": "claude_hook",
                        "kind": "pause_request",
                        "occurred_at": t4,
                        "dedupe_key": "dk-pause-1",
                        "payload": {
                            "provider_request_id": "req-q1",
                            "kind": "structured_question",
                            "title": "Confirm",
                            "question": "Ship it?",
                            "options": ["Yes", "No"],
                            "can_respond": True,
                        },
                    },
                    {
                        "runtime_key": rk,
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-rt",
                        "source": "claude_hook",
                        "kind": "delegation_signal",
                        "occurred_at": t4,
                        "dedupe_key": "dk-del-1",
                        "payload": {
                            "delegation": {
                                "observed_at": t4,
                                "items": [{"id": "sub-1", "kind": "subagent", "status": "running", "description": "Audit"}],
                            }
                        },
                    },
                ]
                py_2, rs_2 = await call_both(batch_2)
                assert py_2 == rs_2
                assert rs_2["delegation_facts"]["promoted"] == 1

                # Batch 3: pause_resolution + terminal_signal (run_completed settling Console turn)
                batch_3 = [
                    {
                        "runtime_key": rk,
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-rt",
                        "source": "claude_hook",
                        "kind": "pause_resolution",
                        "occurred_at": t5,
                        "dedupe_key": "dk-pause-res-1",
                        "payload": {
                            "provider_request_id": "req-q1",
                            "status": "answered",
                            "response_text": "Yes",
                        },
                    },
                    {
                        "runtime_key": rk,
                        "session_id": sid,
                        "thread_id": tid,
                        "run_id": rid,
                        "provider": "claude",
                        "device_id": "dev-rt",
                        "source": "claude_print",
                        "kind": "terminal_signal",
                        "occurred_at": t6,
                        "dedupe_key": "dk-term-1",
                        "payload": {
                            "terminal_state": "run_completed",
                            "exit_code": 0,
                        },
                    },
                ]
                py_3, rs_3 = await call_both(batch_3)
                assert py_3 == rs_3

                # Compare resulting DB state across all touched tables
                def snap(db_path: Path) -> dict:
                    conn = sqlite3.connect(str(db_path))
                    try:
                        rt = conn.execute(
                            "SELECT runtime_key, phase, phase_source, active_tool, terminal_state, "
                            "runtime_version, pending_interaction_id, last_asserted_at "
                            "FROM live_runtime_state ORDER BY runtime_key"
                        ).fetchall()
                        st = conn.execute(
                            "SELECT session_id, activity_run_id, activity_kind, activity_tool, "
                            "delegation_count, runtime_meta_json "
                            "FROM live_session_state ORDER BY session_id"
                        ).fetchall()
                        # Normalize JSON key ordering in runtime_meta_json
                        st_norm = [(r[0], r[1], r[2], r[3], r[4], json.loads(r[5]) if r[5] else None) for r in st]
                        aliases = conn.execute(
                            "SELECT thread_id, provider, alias_kind, alias_value "
                            "FROM live_session_thread_aliases ORDER BY alias_kind, alias_value"
                        ).fetchall()
                        previews = conn.execute(
                            "SELECT session_id, turn_key, seq, preview_text, source FROM live_session_live_previews ORDER BY session_id"
                        ).fetchall()
                        inter = conn.execute(
                            "SELECT request_key, kind, status, can_respond, response_text "
                            "FROM live_interaction_requests ORDER BY request_key"
                        ).fetchall()
                        runs = conn.execute("SELECT id, exit_status, ended_at IS NOT NULL FROM live_session_runs ORDER BY id").fetchall()
                        turns = conn.execute("SELECT id, state, error FROM live_console_turns ORDER BY id").fetchall()
                        cat = conn.execute(
                            "SELECT session_id, cwd, git_branch, last_console_result_outcome FROM live_session_catalog ORDER BY session_id"
                        ).fetchall()
                        live_s = conn.execute(
                            "SELECT session_id, provider, device_id, state FROM live_sessions ORDER BY session_id"
                        ).fetchall()
                        return {
                            "rt": rt,
                            "st": st_norm,
                            "aliases": aliases,
                            "previews": previews,
                            "inter": inter,
                            "runs": runs,
                            "turns": turns,
                            "cat": cat,
                            "live_s": live_s,
                        }
                    finally:
                        conn.close()

                assert snap(py_db) == snap(rs_db)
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
        shutil.rmtree(sock_dir, ignore_errors=True)


def test_rust_catalogd_sql_table_names_exist_in_live_store_schema(tmp_path: Path):
    """Static guard: every SQL table name referenced in Rust catalogd exists in the live schema.

    Prevents ORM-class-to-table typos like `live_machine_sleeps` vs `machine_sleeps`
    in rarely taken SQL branches.
    """
    import re
    import sqlite3

    db_path = tmp_path / "schema_audit.db"
    engine = create_catalog_engine(db_path)
    initialize_catalog_schema(engine)
    engine.dispose()

    conn = sqlite3.connect(str(db_path))
    try:
        valid_tables = {row[0] for row in conn.execute("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')").fetchall()}
    finally:
        conn.close()
    valid_tables |= {"sqlite_master", "sqlite_schema", "sqlite_sequence", "sqlite_stat1", "json_each"}

    # Extract SQL string literals (concatenated Rust string fragments) from catalogd sources.
    src_dir = REPO_ROOT / "runtime-host" / "crates" / "longhouse-catalogd" / "src"
    assert src_dir.is_dir(), f"missing Rust catalogd source dir: {src_dir}"

    cte_pattern = re.compile(r"\bWITH\s+(?:RECURSIVE\s+)?([a-z_][a-z0-9_]*)\s+AS\s*\(", re.IGNORECASE)
    table_pattern = re.compile(r"\b(?:FROM|INTO|UPDATE|JOIN)\s+([a-z_][a-z0-9_]*)\b")
    # Rust prose in comments/error strings uses common English words after FROM/INTO/UPDATE/JOIN;
    # every real catalog SQL table has either an underscore or is one of the single-word tables.
    single_word_tables = {t for t in valid_tables if "_" not in t}
    string_lit_pattern = re.compile(r'"((?:[^"\\]|\\.)*)"')

    unknown: list[tuple[str, int, str]] = []
    for rs_file in sorted(src_dir.glob("*.rs")):
        text = rs_file.read_text()
        # Drop #[cfg(test)] mod tests sections if present, though checking everything is fine;
        # gather file-local CTE names declared in SQL literals.
        local_ctes = set(cte_pattern.findall(text))
        for match in string_lit_pattern.finditer(text):
            lit = match.group(1)
            # Only inspect literals that look like SQL statements.
            if not any(kw in lit for kw in ("SELECT ", "INSERT ", "UPDATE ", "DELETE ", "FROM ", "JOIN ")):
                continue
            for tbl_match in table_pattern.finditer(lit):
                tbl = tbl_match.group(1)
                if "_" not in tbl and tbl not in single_word_tables:
                    continue
                if tbl not in valid_tables and tbl not in local_ctes:
                    line_no = text[: match.start()].count("\n") + 1
                    unknown.append((rs_file.name, line_no, tbl))

    assert not unknown, f"Rust catalogd references unknown SQLite tables: {unknown}"
