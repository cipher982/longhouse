"""Shared test helpers for storage-v2 catalogd RPC tests."""

from __future__ import annotations

import hashlib
import json
from datetime import datetime
from pathlib import Path
from uuid import UUID
from uuid import uuid4

import pytest

from zerg.catalogd.client import CatalogClient
from zerg.storage_v2.contracts import EnvelopeIdentity
from zerg.storage_v2.contracts import envelope_id

TEST_CATALOG_RPC_TIMEOUT_SECONDS = 15.0


def _catalog_client(socket_path: Path) -> CatalogClient:
    """Direct-daemon assertions must not inherit the production 1 s RPC budget."""

    return CatalogClient(socket_path, default_timeout_seconds=TEST_CATALOG_RPC_TIMEOUT_SECONDS)


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-storage-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


def _epoch_params(
    *,
    epoch: UUID,
    opened_at: datetime,
    predecessor: UUID | None = None,
    provider: str = "codex",
) -> dict:
    return {
        "tenant_id": "tenant-a",
        "machine_id": "cinder",
        "provider": provider,
        "opaque_source_id": "history.jsonl",
        "source_epoch": str(epoch),
        "range_kind": "byte_offset",
        "predecessor_source_epoch": str(predecessor) if predecessor is not None else None,
        "opened_at": opened_at.isoformat(),
    }


def _raw_params(
    *,
    epoch: UUID,
    session_id: UUID,
    start: int,
    end: int,
    records: tuple[bytes, ...],
    sealed_at: datetime,
    predecessor: UUID | None = None,
    opaque_source_id: str = "history.jsonl",
    machine_id: str = "cinder",
    provider: str = "codex",
    provider_session_id: str | None = None,
    subagent: dict | None = None,
    provider_facts: tuple[dict, ...] = (),
) -> dict:
    record_hashes = tuple(hashlib.sha256(record).digest() for record in records)
    identity = EnvelopeIdentity(
        tenant_id="tenant-a",
        machine_id=machine_id,
        provider=provider,
        opaque_source_id=opaque_source_id,
        source_epoch=epoch,
        range_kind="byte_offset",
        range_start=start,
        range_end=end,
        record_hashes=record_hashes,
    )
    envelope = envelope_id(identity)
    payload_hash = hashlib.sha256(b"payload:" + b"".join(records)).hexdigest()
    object_hash = hashlib.sha256(b"compressed:" + b"".join(records)).hexdigest()
    return {
        "protocol_version": 2,
        "tenant_id": "tenant-a",
        "owner_id": "42",
        "session_id": str(session_id),
        "machine_id": machine_id,
        "provider": provider,
        "opaque_source_id": opaque_source_id,
        "source_epoch": str(epoch),
        "predecessor_source_epoch": str(predecessor) if predecessor is not None else None,
        "epoch_opened_at": sealed_at.isoformat(),
        "range_kind": "byte_offset",
        "range_start": start,
        "range_end": end,
        "record_hashes": [value.hex() for value in record_hashes],
        "envelope_id": envelope,
        "object_hash": object_hash,
        "payload_hash": payload_hash,
        "compressed_hash": object_hash,
        "object_path": f"raw/{object_hash[:2]}/{object_hash}.zst",
        "uncompressed_size": sum(len(record) for record in records),
        "compressed_size": max(1, sum(len(record) for record in records) // 2),
        "provenance_kind": "native",
        "render_state": "pending",
        "media_refs": [],
        "projectors": ["render-v2"],
        "render_manifest": None,
        "provider_facts": list(provider_facts),
        "session_facts": {
            "environment": "local",
            "project": "longhouse",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "git_branch": "main",
            "started_at": sealed_at.isoformat(),
            "last_activity_at": sealed_at.isoformat(),
            "ended_at": None,
            "origin_kind": "shadow",
            "hidden_from_default_timeline": False,
            "launch_actor": None,
            "launch_surface": None,
            **({"provider_session_id": provider_session_id} if provider_session_id else {}),
            **(subagent or {}),
        },
        "sealed_at": sealed_at.isoformat(),
    }


def _render_manifest(
    generation_id: UUID,
    *,
    seed: bytes = b"render-object",
    position: int = 0,
    opaque_source_id: str = "history.jsonl",
    source_epoch: UUID | None = None,
    provider: str = "codex",
) -> dict:
    source_epoch = source_epoch or UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    object_hash = hashlib.sha256(seed).hexdigest()
    first_key = json.dumps(
        [
            1_700_000_000_000_000 + position,
            "cinder",
            provider,
            opaque_source_id,
            str(source_epoch),
            position,
            0,
        ],
        separators=(",", ":"),
    )
    return {
        "generation_id": str(generation_id),
        "parser_revision": "engine-parser-v2",
        "ordering_revision": "semantic-order-v2",
        "object_id": object_hash,
        "object_hash": object_hash,
        "payload_hash": hashlib.sha256(b"render-payload").hexdigest(),
        "object_path": f"render/v2/{object_hash[:2]}/{object_hash}.zst",
        "uncompressed_size": 100,
        "compressed_size": 80,
        "event_count": 1,
        "first_order_key": first_key,
        "last_order_key": first_key,
        "user_messages": 1,
        "assistant_messages": 0,
        "tool_calls": 0,
        "abandoned_events": 0,
        "first_user_message_preview": "Build it",
        "last_visible_text_preview": "Build it",
    }
