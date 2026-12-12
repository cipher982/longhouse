"""The rows a released catalogd writes into the catalog the upgrade-path test opens.

Two programs use this file. scripts/qa/catalog-upgrade-fixture.py runs it as a
script with a released tree's `zerg` on the path, so the catalog it seeds is
the one that release creates. test_catalogd_upgrade_path.py imports it under the
current code for the same ids and envelope shapes, to read those rows back and
to write the next envelope. So it uses only what every release has: the
catalogd RPC protocol, CatalogDaemon, CatalogClient and envelope_id.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import sys
from datetime import UTC
from datetime import datetime
from pathlib import Path
from uuid import UUID

READY_SESSION = UUID("6f1c0d6e-0000-4000-8000-000000000001")
READY_EPOCH = UUID("6f1c0d6e-0000-4000-8000-000000000002")
READY_GENERATION = UUID("6f1c0d6e-0000-4000-8000-000000000003")
PENDING_SESSION = UUID("6f1c0d6e-0000-4000-8000-000000000004")
PENDING_EPOCH = UUID("6f1c0d6e-0000-4000-8000-000000000005")
SEALED_AT = datetime(2026, 11, 16, 12, 0, tzinfo=UTC)
RECORD = b'{"type":"user","text":"Build it"}\n'


def raw_params(*, session_id: UUID, epoch: UUID, position: int, render: bool) -> dict:
    """One envelope of RECORD at byte offset position * len(RECORD)."""

    from zerg.storage_v2.contracts import EnvelopeIdentity
    from zerg.storage_v2.contracts import envelope_id

    source = f"{session_id}.jsonl"
    start, end = position * len(RECORD), (position + 1) * len(RECORD)
    record_hash = hashlib.sha256(RECORD).digest()
    identity = EnvelopeIdentity(
        tenant_id="tenant-a",
        machine_id="cinder",
        provider="codex",
        opaque_source_id=source,
        source_epoch=epoch,
        range_kind="byte_offset",
        range_start=start,
        range_end=end,
        record_hashes=(record_hash,),
    )
    object_hash = hashlib.sha256(b"compressed:%d:" % position + RECORD + str(session_id).encode()).hexdigest()
    params = {
        "protocol_version": 2,
        "tenant_id": "tenant-a",
        "owner_id": "42",
        "session_id": str(session_id),
        "machine_id": "cinder",
        "provider": "codex",
        "opaque_source_id": source,
        "source_epoch": str(epoch),
        "predecessor_source_epoch": None,
        "epoch_opened_at": SEALED_AT.isoformat(),
        "range_kind": "byte_offset",
        "range_start": start,
        "range_end": end,
        "record_hashes": [record_hash.hex()],
        "envelope_id": envelope_id(identity),
        "object_hash": object_hash,
        "payload_hash": hashlib.sha256(b"payload:" + object_hash.encode()).hexdigest(),
        "compressed_hash": object_hash,
        "object_path": f"raw/{object_hash[:2]}/{object_hash}.zst",
        "uncompressed_size": len(RECORD),
        "compressed_size": len(RECORD) // 2,
        "provenance_kind": "native",
        "render_state": "pending",
        "media_refs": [],
        "projectors": ["render-v2"],
        "render_manifest": None,
        "provider_facts": [],
        "session_facts": {
            "environment": "local",
            "project": "longhouse",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "git_branch": "main",
            "started_at": SEALED_AT.isoformat(),
            "last_activity_at": SEALED_AT.isoformat(),
            "ended_at": None,
            "origin_kind": "shadow",
            "hidden_from_default_timeline": False,
            "launch_actor": None,
            "launch_surface": None,
        },
        "sealed_at": SEALED_AT.isoformat(),
    }
    if render:
        params.update(render_state="ready", projectors=["search-v2"], render_manifest=_render_manifest(source, epoch, position))
    return params


def _render_manifest(source: str, epoch: UUID, position: int) -> dict:
    object_hash = hashlib.sha256(b"render-object:%d" % position).hexdigest()
    order_key = json.dumps(
        [1_700_000_000_000_000 + position, "cinder", "codex", source, str(epoch), position, 0],
        separators=(",", ":"),
    )
    return {
        "generation_id": str(READY_GENERATION),
        "parser_revision": "engine-parser-v2",
        "ordering_revision": "semantic-order-v2",
        "object_id": object_hash,
        "object_hash": object_hash,
        "payload_hash": hashlib.sha256(b"render-payload:%d" % position).hexdigest(),
        "object_path": f"render/v2/{object_hash[:2]}/{object_hash}.zst",
        "uncompressed_size": 100,
        "compressed_size": 80,
        "event_count": 1,
        "first_order_key": order_key,
        "last_order_key": order_key,
        "user_messages": 1,
        "assistant_messages": 0,
        "tool_calls": 0,
        "abandoned_events": 0,
        "first_user_message_preview": "Build it",
        "last_visible_text_preview": "Build it",
    }


# The envelopes the released catalogd commits: two rendered envelopes of one
# session and one raw-only envelope of another.
SEEDED = (
    {"session_id": READY_SESSION, "epoch": READY_EPOCH, "position": 0, "render": True},
    {"session_id": READY_SESSION, "epoch": READY_EPOCH, "position": 1, "render": True},
    {"session_id": PENDING_SESSION, "epoch": PENDING_EPOCH, "position": 0, "render": False},
)


async def seed(database_path: Path, socket_path: Path) -> None:
    from zerg.catalogd.client import CatalogClient
    from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon

    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path, default_timeout_seconds=30.0)
    try:
        for envelope in SEEDED:
            committed = await client.call("storage.raw_object.commit.v2", raw_params(**envelope))
            if committed.get("created") is not True:
                raise SystemExit(f"the released catalogd did not create {envelope}: {committed}")
    finally:
        await client.close()
        await daemon.close()


if __name__ == "__main__":
    asyncio.run(seed(Path(sys.argv[1]), Path(sys.argv[2])))
