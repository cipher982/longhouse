"""A Machine Agent heartbeat does not empty the timeline's row projection cache.

Every heartbeat moves ``machine_heartbeat.received_at`` on every row of that
machine, and the row cache keyed on it, so on david010 (2026-12-14) not one of
50 rows hit between reads 1.5 s apart and every timeline read re-projected the
whole page. The projection reads the heartbeat only as the host state it implies
and as ``host.observed_at``; a read after a newer heartbeat must reuse the
cached row and still serve exactly what a fresh projection serves.
"""

from __future__ import annotations

import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite.live_catalog_harness import RustCatalogDaemon  # noqa: E402
from tests_lite.test_late_run_evidence_after_terminal import OWNER_ID  # noqa: E402
from tests_lite.test_late_run_evidence_after_terminal import _heartbeat_apply  # noqa: E402
from tests_lite.test_late_run_evidence_after_terminal import _seed_helm_session  # noqa: E402
from zerg.catalogd.client import CatalogClient  # noqa: E402
from zerg.catalogd.schema import create_catalog_engine  # noqa: E402
from zerg.catalogd.schema import initialize_catalog_schema  # noqa: E402
from zerg.services import live_catalog_timeline  # noqa: E402

NO_EVIDENCE = {"schema_version": 3, "activity": [], "control": [], "identities": []}


async def _snapshot(client: CatalogClient) -> dict:
    return await client.call(
        "session.timeline.list.v2",
        {
            "project": "zerg",
            "provider": None,
            "environment": None,
            "include_test": False,
            "hide_autonomous": True,
            "include_automation": False,
            "device_id": None,
            "days_back": 7,
            "limit": 20,
            "offset": 0,
            "owner_id": OWNER_ID,
            "include_state_heads": True,
        },
    )


@pytest.mark.asyncio
async def test_a_newer_heartbeat_reuses_the_cached_row_and_serves_its_time():
    root = Path("/tmp") / f"lhcd-rowcache-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    database_path, socket_path = root / "live.db", root / "catalogd.sock"
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    now = datetime.now(UTC).replace(microsecond=0)
    _seed_helm_session(engine, session_id=str(uuid4()), run_id=str(uuid4()), now=now)
    engine.dispose()

    daemon = RustCatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    live_catalog_timeline.clear_timeline_row_projection_cache()
    try:
        first_beat = now - timedelta(seconds=20)
        await _heartbeat_apply(client, received_at=first_beat, evidence=NO_EVIDENCE, sequence=1)
        first = live_catalog_timeline.project_catalog_timeline_snapshot(await _snapshot(client))
        [first_card] = first.sessions
        assert first_card.head.session_state.host.state == "online"
        assert first_card.head.session_state.host.observed_at == first_beat
        cached_rows = len(live_catalog_timeline._timeline_row_cache)

        second_beat = now - timedelta(seconds=5)
        await _heartbeat_apply(client, received_at=second_beat, evidence=NO_EVIDENCE, sequence=2)
        snapshot = await _snapshot(client)
        second = live_catalog_timeline.project_catalog_timeline_snapshot(snapshot)
        [second_card] = second.sessions

        # Served from the cache: no new entry for the newer heartbeat.
        assert len(live_catalog_timeline._timeline_row_cache) == cached_rows
        assert second_card.head.session_state.host.observed_at == second_beat
        # And exactly what a fresh projection of the same snapshot serves.
        [row] = snapshot["rows"]
        fresh = live_catalog_timeline.project_catalog_session_facts(
            row["facts"],
            observed_at=datetime.fromisoformat(snapshot["observed_at"]),
            canonical_heads=row["heads"],
            commit_seq=int(snapshot["commit_seq"]),
        )
        assert second_card.head.model_dump() == fresh.model_dump()
    finally:
        live_catalog_timeline.clear_timeline_row_projection_cache()
        await daemon.close()
        for path in root.iterdir():
            path.unlink(missing_ok=True)
        root.rmdir()
