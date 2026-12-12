"""Cross-language golden parity tests for Rust `longhouse-catalogd --reader`.

Proves that `longhouse-catalogd --reader` answers all 16 `READER_METHODS` and
`ping.v2` identically to Python `CatalogDaemon`, enforces the pinned schema
generation and read-only fence (exit 3 on schema/identity drift even with a
parked unread client socket), and integrates with `CatalogdSupervisor`.
"""

from __future__ import annotations

import asyncio
import os
import re
import shutil
import socket
import sqlite3
from pathlib import Path
from uuid import uuid4

import pytest

from tests_lite.test_catalogd_reader import _reader_calls
from tests_lite.test_catalogd_reader import _seed
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import encode_frame
from zerg.catalogd.routing import READER_METHODS
from zerg.catalogd.schema import CATALOG_SCHEMA_GENERATION
from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.server import CatalogDaemon
from zerg.services.catalogd_supervisor import CatalogdSupervisor
from zerg.services.catalogd_supervisor import _resolve_rust_catalogd_bin

REPO_ROOT = Path(__file__).resolve().parents[2]
RUST_CORE_LIB = REPO_ROOT / "runtime-host" / "crates" / "longhouse-catalog-core" / "src" / "lib.rs"


def _rust_bin() -> Path:
    resolved = _resolve_rust_catalogd_bin()
    if resolved is None:
        pytest.skip("longhouse-catalogd Rust binary not built")
    return Path(resolved)


@pytest.fixture
def root():
    path = Path("/tmp") / f"lhrc-{uuid4().hex[:10]}"
    path.mkdir(mode=0o700)
    yield path
    shutil.rmtree(path, ignore_errors=True)


def test_rust_catalog_core_pins_match_python_schema_and_reader_methods():
    """Rust `longhouse-catalog-core` must stay pinned to Python's schema & method set."""
    source = RUST_CORE_LIB.read_text(encoding="utf-8")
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


async def _wait_for_ping(client: CatalogClient, timeout: float = 5.0) -> dict:
    deadline = asyncio.get_running_loop().time() + timeout
    last_exc: Exception | None = None
    while asyncio.get_running_loop().time() < deadline:
        try:
            return await client.call("ping.v2", timeout_seconds=1.0)
        except Exception as exc:  # noqa: BLE001
            last_exc = exc
            await asyncio.sleep(0.02)
    raise AssertionError(f"Rust catalogd reader did not answer ping.v2: {last_exc}")


def _strip_volatile(payload: dict) -> dict:
    copied = dict(payload)
    copied.pop("observed_at", None)
    copied.pop("oldest_lag_seconds", None)
    return copied


@pytest.mark.asyncio
async def test_rust_reader_exact_parity_across_all_16_methods(root):
    rust_bin = _rust_bin()
    database = root / "live.db"
    writer_sock = root / "catalogd.sock"
    reader_sock = root / "reader.sock"
    object_root = root / "objects"

    daemon = CatalogDaemon(database_path=database, socket_path=writer_sock)
    await daemon.start()
    writer_client = CatalogClient(writer_sock, reuse_connections=True)
    reader_client = CatalogClient(reader_sock, reuse_connections=True)
    proc: asyncio.subprocess.Process | None = None
    try:
        session = await _seed(writer_client, object_root, objects=3)
        ping_writer = await writer_client.call("ping.v2")
        revision = int(ping_writer["commit_seq"])
        ids_resp = await writer_client.call(
            "storage.session.render_objects.ids.v2",
            {
                "session_id": str(session.session_id),
                "generation_id": str(session.generation_id),
                "snapshot_revision": revision,
                "after_object_id": None,
                "limit": 100,
            },
        )
        object_ids = ids_resp["object_ids"]
        assert len(object_ids) == 3

        boot_id = f"parity-{uuid4().hex[:8]}"
        proc = await asyncio.create_subprocess_exec(
            str(rust_bin),
            "--reader",
            "--database",
            str(database),
            "--socket",
            str(reader_sock),
            "--runtime-boot-id",
            boot_id,
        )
        reader_ping = await _wait_for_ping(reader_client)
        assert reader_ping["role"] == "reader"
        assert reader_ping["ready"] is True
        assert reader_ping["catalog_id"] == ping_writer["catalog_id"]
        assert reader_ping["schema_version"] == CATALOG_SCHEMA_VERSION
        assert reader_ping["schema_generation"] == CATALOG_SCHEMA_GENERATION
        assert reader_ping["runtime_boot_id"] == boot_id
        assert "commit_seq" not in reader_ping
        assert "writer_admission" not in reader_ping

        calls = _reader_calls(session, revision, object_ids)
        assert set(calls) == READER_METHODS

        for method, params in calls.items():
            py_answer = await writer_client.call(method, params)
            rs_answer = await reader_client.call(method, params)
            assert _strip_volatile(rs_answer) == _strip_volatile(py_answer), f"parity mismatch on {method}"

        # Seed a legacy media ref with NULL envelope_id so map_rebuild_media_row exercises nullable envelope_id.
        import sqlite3 as _sqlite3

        with _sqlite3.connect(str(database)) as _conn:
            _conn.execute(
                "INSERT INTO media_objects (media_hash, state, mime_type, byte_size, object_path, commit_seq, observed_at, created_at, updated_at) "
                "VALUES ('a' || hex(zeroblob(31)), 'present', 'image/png', 10, 'media/aa/a.png', 1, '2026-12-12 00:00:00', '2026-12-12 00:00:00', '2026-12-12 00:00:00')"
            )
            _conn.execute(
                "INSERT INTO session_media_refs (session_id, media_hash, envelope_id, ref_key, state, commit_seq, created_at) "
                "VALUES (?, 'a' || hex(zeroblob(31)), NULL, 'legacy:0', 'active', 1, '2026-12-12 00:00:00')",
                (str(session.session_id),),
            )
            _conn.commit()

        # Exercise all 5 rebuild_inputs.page.v2 sections
        for section in ("raw_objects", "facts", "render_objects", "media", "checked"):
            page_params = {"session_id": str(session.session_id), "section": section, "after": None, "limit": 2}
            py_page = await writer_client.call("storage.session.rebuild_inputs.page.v2", page_params)
            rs_page = await reader_client.call("storage.session.rebuild_inputs.page.v2", page_params)
            assert rs_page == py_page, f"parity mismatch on rebuild page section={section}"
            if section == "media":
                assert len(rs_page["rows"]) == 1 and rs_page["rows"][0]["envelope_id"] is None

        # Write methods must be rejected with unknown_method on reader.sock
        with pytest.raises(CatalogRemoteError) as exc_info:
            await reader_client.call("storage.session.delete.v2", {})
        assert exc_info.value.code == "unknown_method"
    finally:
        await writer_client.close()
        await reader_client.close()
        if proc is not None and proc.returncode is None:
            proc.terminate()
            try:
                await asyncio.wait_for(proc.wait(), timeout=3.0)
            except TimeoutError:
                proc.kill()
                await proc.wait()
        await daemon.close()


@pytest.mark.asyncio
async def test_rust_reader_fences_and_exits_3_even_with_parked_unread_socket(root):
    rust_bin = _rust_bin()
    database = root / "live.db"
    writer_sock = root / "catalogd.sock"
    reader_sock = root / "reader.sock"

    daemon = CatalogDaemon(database_path=database, socket_path=writer_sock)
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
        await _wait_for_ping(reader_client)

        # Park an unread client with ~200 KB of pipelined pings, mirroring test_catalogd_reader.py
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

        # Mutate catalog_id under the reader's feet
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


@pytest.mark.asyncio
async def test_supervisor_spawns_rust_reader_and_routes_reads(root, monkeypatch):
    rust_bin = _rust_bin()
    monkeypatch.setenv("LONGHOUSE_CATALOGD_BIN", str(rust_bin))
    monkeypatch.setenv("LONGHOUSE_CATALOG_READER_IMPL", "auto")

    supervisor = CatalogdSupervisor(
        database_path=root / "live.db",
        socket_path=root / "catalogd.sock",
        reader_enabled=True,
    )
    try:
        await supervisor.start(readiness_timeout_seconds=10.0)
        assert supervisor.reader_health_client is not None
        ping = await _wait_for_ping(supervisor.reader_health_client, timeout=5.0)
        assert ping["role"] == "reader"
        assert ping["ready"] is True
        # Confirm it is actually our Rust binary, not Python
        cmdline = Path(f"/proc/{ping['pid']}/cmdline").read_text(encoding="utf-8", errors="ignore")
        assert "longhouse-catalogd" in cmdline
        health = await supervisor.client.call("storage.churn.health.v2")
        assert health["ok"] is True
    finally:
        await supervisor.stop()
