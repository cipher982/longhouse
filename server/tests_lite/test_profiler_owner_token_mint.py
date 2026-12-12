"""The propagation profiler's in-container token scripts against a real catalogd.

`scripts/ops/profile-managed-session-propagation.py` mints a short-lived owner
device token inside a hosted tenant container and revokes it when the run ends.
Those scripts run with the container's own environment, so this runs them
verbatim against a real catalog daemon: the minted token must resolve to the
tenant owner, and after the revoke script it must no longer resolve.
"""

from __future__ import annotations

import asyncio
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import sys
from pathlib import Path
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.services.catalogd_supervisor as catalogd_supervisor  # noqa: E402
from zerg.catalogd.client import CatalogClient  # noqa: E402
from zerg.catalogd.schema import create_catalog_engine  # noqa: E402
from zerg.catalogd.schema import initialize_catalog_schema  # noqa: E402
from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon  # noqa: E402
from zerg.models.live_store import LiveUser  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[2]
OPS = REPO_ROOT / "scripts" / "ops"


def _load_profiler():
    sys.path.insert(0, str(OPS))
    try:
        spec = importlib.util.spec_from_file_location("profile_managed_session_propagation", OPS / "profile-managed-session-propagation.py")
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = module
        spec.loader.exec_module(module)
        return module
    finally:
        sys.path.remove(str(OPS))


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-mint-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _run_container_script(source: str, *argv: str) -> str:
    """Run a script the way `docker exec -i <container> python3 - ...` would."""

    saved_argv = sys.argv
    sys.argv = ["-", *argv]
    out = io.StringIO()
    try:
        with contextlib.redirect_stdout(out):
            exec(compile(source, "<container-script>", "exec"), {"__name__": "__main__"})
    finally:
        sys.argv = saved_argv
    return out.getvalue()


async def _resolves(client: CatalogClient, token: str) -> dict | None:
    result = await client.call(
        "auth.device.resolve.v2",
        {
            "token_hash": hashlib.sha256(token.encode()).hexdigest(),
            "touch_last_used": False,
            "touch_interval_seconds": 300,
        },
    )
    return result if result.get("valid") is True else None


@pytest.mark.asyncio
async def test_profiler_mints_an_owner_device_token_and_revokes_it(daemon_paths, monkeypatch):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            LiveUser.__table__.insert().values(id=3, email="svc@example.com", role="USER", provider="service", is_active=True)
        )
        connection.execute(
            LiveUser.__table__.insert().values(id=7, email="owner@example.com", role="ADMIN", provider="control-plane", is_active=True)
        )
    engine.dispose()
    monkeypatch.setattr(catalogd_supervisor, "catalogd_paths", lambda: (database_path, socket_path))
    profiler = _load_profiler()

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        stdout = await asyncio.to_thread(_run_container_script, profiler.MINT_OWNER_DEVICE_TOKEN_SCRIPT, "propagation-profiler-test")
        minted = profiler.parse_minted_device_token(stdout)
        assert minted is not None, stdout
        assert minted["owner_id"] == 7

        resolved = await _resolves(client, minted["token"])
        assert resolved is not None
        assert resolved["user"]["id"] == 7
        assert resolved["token"]["device_id"] == "propagation-profiler-test"

        revoked = await asyncio.to_thread(
            _run_container_script,
            profiler.REVOKE_OWNER_DEVICE_TOKEN_SCRIPT,
            str(minted["owner_id"]),
            minted["token_id"],
        )
        assert json.loads(revoked.strip().splitlines()[-1])
        assert await _resolves(client, minted["token"]) is None
    finally:
        await client.close()
        await daemon.close()


def test_mint_scripts_use_the_container_environment_as_is():
    profiler = _load_profiler()
    for source in (profiler.MINT_OWNER_DEVICE_TOKEN_SCRIPT, profiler.REVOKE_OWNER_DEVICE_TOKEN_SCRIPT):
        # A hosted tenant refuses TESTING=1, and the live store is catalogd's.
        assert "TESTING" not in source
        assert "DATABASE_URL" not in source
        assert "os.environ" not in source
