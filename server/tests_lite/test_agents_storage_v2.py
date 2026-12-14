from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import os
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import asynccontextmanager
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import httpx
import pytest
from fastapi import FastAPI

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.routers.agents_storage_v2 as storage_router
import zerg.services.raw_object_workers as raw_object_workers
from tests_lite.live_catalog_harness import RustCatalogDaemon as CatalogDaemon
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.config import get_settings
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.agents_auth import verify_agents_token
from zerg.services.raw_object_workers import RawObjectWorkerBusy
from zerg.services.raw_object_workers import RawObjectWorkerPool
from zerg.services.session_pubsub import TOPIC_TIMELINE
from zerg.services.session_pubsub import get_pubsub
from zerg.services.session_pubsub import reset_pubsub_for_test
from zerg.services.session_pubsub import topic_session
from zerg.storage_v2 import envelope_wire
from zerg.storage_v2.contracts import EnvelopeIdentity
from zerg.storage_v2.contracts import RenderDetailCursor
from zerg.storage_v2.contracts import decode_render_detail_cursor_token
from zerg.storage_v2.contracts import envelope_id
from zerg.storage_v2.contracts import hash_records
from zerg.storage_v2.contracts import render_detail_cursor_token
from zerg.storage_v2.contracts import render_event_tag
from zerg.storage_v2.raw_objects import read_raw_object
from zerg.storage_v2.render_objects import MAX_ORDER_TIME_US
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.render_objects import read_render_object
from zerg.storage_v2.render_objects import seal_render_object


class _AdmissionOnlyPool:
    @asynccontextmanager
    async def admission(self, _lane):
        yield

    async def parse_envelope(self, payload, **kwargs):
        return envelope_wire.parse_envelope(payload, **kwargs)

    async def seal(self, *_args, **_kwargs):
        raise AssertionError("rejected request reached storage worker")


class _BusyPool:
    @asynccontextmanager
    async def admission(self, lane):
        raise RawObjectWorkerBusy(f"{lane} full")
        yield


class _ForbiddenRenderAdmission:
    @asynccontextmanager
    async def admission(self, _lane):
        raise AssertionError("request-level render admission must not be reserved")
        yield


class _InlineRenderPool:
    def __init__(self, root):
        self.root = root

    @asynccontextmanager
    async def admission(self, _lane):
        yield

    async def seal(self, spec, *, lane):
        assert lane in {"live", "repair"}
        return seal_render_object(self.root, spec)

    async def read_many(self, items, **kwargs):
        return [await self.read(object_path, object_hash, **kwargs) for object_path, object_hash in items]

    async def read(self, object_path, expected_object_hash, *, lane, queue_timeout_seconds=None):
        assert queue_timeout_seconds == 4.25
        assert lane == "user"
        return read_render_object(self.root, object_path, expected_object_hash=expected_object_hash)


class _BusyRenderReadPool:
    async def read_many(self, items, **kwargs):
        return [await self.read(object_path, object_hash, **kwargs) for object_path, object_hash in items]

    async def read(self, *_args, **_kwargs):
        raise storage_router.RenderObjectWorkerBusy("user read queue is full")


def test_storage_v2_catalog_lane_saturation_preserves_retry_headers():
    remote_error = CatalogRemoteError(
        SimpleNamespace(
            code="resource_exhausted",
            message="catalog read lane is full",
            retryable=True,
            retry_after_ms=25,
            details={},
        )
    )

    with pytest.raises(storage_router.HTTPException) as raised:
        storage_router._raise_catalog_error(remote_error)

    assert raised.value.status_code == 503
    assert raised.value.detail == {
        "code": "resource_exhausted",
        "message": "catalog read lane is full",
        "details": {},
    }
    assert raised.value.headers == {
        "X-Longhouse-Storage-Backpressure": "storage_lane_busy",
        "X-Longhouse-Storage-Lane": "catalog",
        "Retry-After": "1",
    }


def test_storage_v2_writer_queue_full_sends_retry_after_header():
    remote = CatalogRemoteError(
        SimpleNamespace(
            code="resource_exhausted",
            message="catalog writer queue is full",
            retryable=True,
            retry_after_ms=2300,
            details={},
        )
    )
    with pytest.raises(storage_router.HTTPException) as raised:
        storage_router._raise_catalog_error(remote)
    assert raised.value.status_code == 503
    assert raised.value.headers["Retry-After"] == "3"


def _payload(*, tenant_id: str, machine_id: str, epoch: UUID, data: bytes = b"hello\n", provider: str = "codex") -> dict:
    identity = EnvelopeIdentity(
        tenant_id=tenant_id,
        machine_id=machine_id,
        provider=provider,
        opaque_source_id="history.jsonl",
        source_epoch=epoch,
        range_kind="byte_offset",
        range_start=0,
        range_end=len(data),
        record_hashes=hash_records((data,)),
    )
    return {
        "protocol_version": 2,
        "tenant_id": tenant_id,
        "machine_id": machine_id,
        "session_id": "018f0c3a-7b2d-7f10-8a11-123456789abc",
        "provider": provider,
        "opaque_source_id": "history.jsonl",
        "source_epoch": str(epoch),
        "predecessor_source_epoch": None,
        "epoch_opened_at": "2026-07-12T12:00:00+00:00",
        "range_kind": "byte_offset",
        "range_start": 0,
        "range_end": len(data),
        "render": {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
            "parser_revision": "engine-parser-v2",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    "event_id": "user-1",
                    "order_time_us": 1_720_780_400_000_000,
                    "source_position": 0,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": "hello",
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 0,
                },
                {
                    "event_id": "assistant-1",
                    "order_time_us": 1_720_780_400_000_001,
                    "source_position": 1,
                    "event_subordinal": 0,
                    "role": "assistant",
                    "content_text": "world",
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 0,
                },
            ],
        },
        "media": [],
        "session": {
            "environment": "local",
            "project": "longhouse",
            "cwd": "/workspace/longhouse",
            "git_repo": "cipher982/longhouse",
            "git_branch": "main",
            "started_at": "2026-07-12T11:00:00+00:00",
            "last_activity_at": "2026-07-12T12:00:00+00:00",
            "ended_at": None,
            "origin_kind": "shadow",
            "hidden_from_default_timeline": False,
            "launch_actor": None,
            "launch_surface": None,
        },
        "records": [{"source_position": 0, "data_b64": base64.b64encode(data).decode("ascii")}],
        "expected_envelope_id": envelope_id(identity),
    }


def _claude_effort_payload(*, tenant_id: str, machine_id: str, epoch: UUID) -> dict:
    payload = _payload(tenant_id=tenant_id, machine_id=machine_id, epoch=epoch)
    payload["provider"] = "claude"
    payload["session_id"] = str(uuid4())
    raw_values = (
        {
            "type": "user",
            "isMeta": True,
            "promptId": "prompt-effort-1",
            "message": {"role": "user", "content": "<local-command-caveat>native</local-command-caveat>"},
        },
        {
            "type": "user",
            "promptId": "prompt-effort-1",
            "message": {
                "role": "user",
                "content": "<command-name>/effort</command-name>\n<command-args>high</command-args>",
            },
        },
        {
            "type": "user",
            "promptId": "prompt-effort-1",
            "message": {
                "role": "user",
                "content": "<local-command-stdout>Set effort level to high</local-command-stdout>",
            },
        },
        {
            "type": "user",
            "promptId": "prompt-real-1",
            "message": {"role": "user", "content": "Build the real feature after the effort command."},
        },
        {
            "type": "assistant",
            "message": {"role": "assistant", "content": "Done."},
        },
    )
    raw_records: list[tuple[int, bytes]] = []
    position = 0
    for value in raw_values:
        data = json.dumps(value, separators=(",", ":")).encode("utf-8") + b"\n"
        raw_records.append((position, data))
        position += len(data)
    payload["range_end"] = position
    payload["records"] = [
        {"source_position": source_position, "data_b64": base64.b64encode(data).decode("ascii")} for source_position, data in raw_records
    ]
    payload["render"]["records"] = [
        {
            "event_id": "command",
            "order_time_us": 1_720_780_400_000_001,
            "source_position": raw_records[1][0],
            "event_subordinal": 0,
            "role": "user",
            "content_text": raw_values[1]["message"]["content"],
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": 1,
        },
        {
            "event_id": "stdout",
            "order_time_us": 1_720_780_400_000_002,
            "source_position": raw_records[2][0],
            "event_subordinal": 0,
            "role": "user",
            "content_text": raw_values[2]["message"]["content"],
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": 2,
        },
        {
            "event_id": "real-user",
            "order_time_us": 1_720_780_400_000_003,
            "source_position": raw_records[3][0],
            "event_subordinal": 0,
            "role": "user",
            "content_text": raw_values[3]["message"]["content"],
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": 3,
        },
        {
            "event_id": "assistant",
            "order_time_us": 1_720_780_400_000_004,
            "source_position": raw_records[4][0],
            "event_subordinal": 0,
            "role": "assistant",
            "content_text": raw_values[4]["message"]["content"],
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": 4,
        },
    ]
    identity = EnvelopeIdentity(
        tenant_id=tenant_id,
        machine_id=machine_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=epoch,
        range_kind="byte_offset",
        range_start=0,
        range_end=position,
        record_hashes=hash_records(tuple(data for _source_position, data in raw_records)),
    )
    payload["expected_envelope_id"] = envelope_id(identity)
    return payload


_OMP_BACKGROUND_FIXTURE = Path(__file__).parent / "fixtures/omp_background_result"


def _omp_background_job_payload(*, tenant_id: str, machine_id: str, epoch: UUID) -> dict:
    """An envelope built from a real OMP transcript that backgrounds a command.

    The raw records are the captured native lines. The render records are what
    the engine's parser produced for them (``longhouse-engine parse
    --dump-events``), mapped the way the shipper's ``render_record`` maps a
    parsed event, so the test exercises the real seam between the two.
    """

    raw_lines = (_OMP_BACKGROUND_FIXTURE / "omp-background-job-result.jsonl").read_bytes().splitlines(keepends=True)
    starts = [sum(len(line) for line in raw_lines[:index]) for index in range(len(raw_lines))]
    total = sum(len(line) for line in raw_lines)
    engine_events = [
        json.loads(line) for line in (_OMP_BACKGROUND_FIXTURE / "omp-background-job-result.engine-events.jsonl").read_text().splitlines()
    ]
    subordinals: dict[int, int] = {}
    records = []
    for event in engine_events:
        offset = event["source_offset"]
        raw_ordinal = max(index for index, start in enumerate(starts) if start <= offset)
        subordinal = subordinals.get(offset, 0)
        subordinals[offset] = subordinal + 1
        timestamp = datetime.fromisoformat(event["timestamp"].replace("Z", "+00:00"))
        record = {
            "event_id": event["uuid"],
            "order_time_us": (timestamp - datetime(1970, 1, 1, tzinfo=UTC)) // timedelta(microseconds=1),
            "source_position": offset,
            "event_subordinal": subordinal,
            "role": event["role"],
            "content_text": event.get("content_text"),
            "tool_name": event.get("tool_name"),
            "tool_input_json": event.get("tool_input_json"),
            "tool_output_text": event.get("tool_output_text"),
            "tool_call_id": event.get("tool_call_id"),
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": raw_ordinal,
        }
        if event.get("parent_uuid") is not None:
            record["parent_uuid"] = event["parent_uuid"]
        records.append(record)
    records.sort(key=lambda item: (item["order_time_us"], item["source_position"], item["event_subordinal"], item["event_id"]))

    payload = _payload(tenant_id=tenant_id, machine_id=machine_id, epoch=epoch)
    payload["provider"] = "omp"
    payload["session_id"] = engine_events[0]["session_id"]
    payload["opaque_source_id"] = "omp-background-job-result.jsonl"
    payload["range_end"] = total
    payload["records"] = [
        {"source_position": start, "data_b64": base64.b64encode(line).decode("ascii")}
        for start, line in zip(starts, raw_lines, strict=True)
    ]
    payload["render"]["records"] = records
    payload["session"]["cwd"] = "/tmp/agents/smoke"
    identity = EnvelopeIdentity(
        tenant_id=tenant_id,
        machine_id=machine_id,
        provider="omp",
        opaque_source_id=payload["opaque_source_id"],
        source_epoch=epoch,
        range_kind="byte_offset",
        range_start=0,
        range_end=total,
        record_hashes=hash_records(tuple(raw_lines)),
    )
    payload["expected_envelope_id"] = envelope_id(identity)
    return payload


def test_storage_v2_session_facts_accept_provider_conversation_identity():
    payload = _payload(tenant_id="tenant", machine_id="machine", epoch=uuid4())
    payload["session"]["provider_session_id"] = "provider-thread-new"

    _spec, parsed = envelope_wire.parse_envelope(
        payload,
        tenant_id="tenant",
        machine_id="machine",
        lane="live",
    )

    assert parsed["session_facts"]["provider_session_id"] == "provider-thread-new"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "stage,field",
    [("commit", "object_hash"), ("replay", "envelope_id"), ("replay", "object_hash")],
)
async def test_storage_v2_misrouted_receipt_is_not_acknowledged(monkeypatch, stage, field):
    async with _storage_v2_stack(
        monkeypatch,
        render_pool_factory=_InlineRenderPool,
        prefix="lh2-receipt-identity-",
    ) as stack:
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        route = "/agents/storage/v2/envelopes"
        headers = {"X-Longhouse-Storage-Lane": "live"}
        if stage == "replay":
            baseline = await stack.client.post(route, json=payload, headers=headers)
            assert baseline.status_code == 200, baseline.text

        call = stack.catalog.call
        committed_receipts = []

        async def misroute_receipt(method, *args, **kwargs):
            result = await call(method, *args, **kwargs)
            if stage == "commit" and method == "storage.raw_object.commit.v2":
                receipt = result["receipt"]
                committed_receipts.append(receipt)
                return {**result, "receipt": {**receipt, field: "0" * 64}}
            if stage == "replay" and method == "storage.raw_object.exists.batch.v2":
                item = result["objects"][0]
                receipt = item["receipt"]
                committed_receipts.append(receipt)
                return {**result, "objects": [{**item, "receipt": {**receipt, field: "0" * 64}}]}
            return result

        with monkeypatch.context() as fault:
            fault.setattr(stack.catalog, "call", misroute_receipt)
            rejected = await stack.client.post(route, json=payload, headers=headers)
        assert rejected.status_code == 503, rejected.text
        assert rejected.json()["detail"]["code"] == "catalog_unavailable"

        recovered = await stack.client.post(route, json=payload, headers=headers)
        assert recovered.status_code == 200, recovered.text
        assert recovered.json() == committed_receipts[0]
        assert recovered.json()["envelope_id"] == payload["expected_envelope_id"]


@pytest.mark.asyncio
async def test_storage_v2_render_reader_saturation_is_not_reported_as_corruption(monkeypatch):
    session_id = uuid4()
    generation_id = uuid4()

    class _Catalog:
        async def call(self, *_args, **_kwargs):
            return {
                "found": True,
                "current_generation_id": str(generation_id),
                "generation": {
                    "generation_id": str(generation_id),
                    "event_count": 1,
                },
                "abandoned_events": 0,
                "objects": [
                    {
                        "object_path": f"render/v2/{'a' * 2}/{'a' * 64}.zst",
                        "object_hash": "a" * 64,
                        "source_envelope_id": "b" * 64,
                    }
                ],
            }

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: _Catalog())
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: _BusyRenderReadPool())

    with pytest.raises(storage_router.HTTPException) as raised:
        await storage_router.read_storage_v2_session_events_page(
            session_id=session_id,
            owner_id="1",
            cursor=None,
            anchor="tail",
            limit=20,
        )

    assert raised.value.status_code == 503
    assert raised.value.detail["code"] == "render_read_busy"
    assert raised.value.headers == {"Retry-After": "1"}


@pytest.mark.asyncio
async def test_storage_v2_claude_tail_stops_after_requested_head_window_without_raw_replay(monkeypatch):
    session_id = uuid4()
    generation_id = uuid4()
    source_epoch = uuid4()
    decoded_by_path = {}
    manifests = []

    for position in range(120, 0, -1):
        object_hash = f"{position:064x}"
        source_envelope_id = f"{position + 1000:064x}"
        record = RenderRecord(
            event_id=f"event-{position}",
            order_time_us=position,
            source_position=position,
            event_subordinal=0,
            role="user",
            content_text=f"message {position}",
            interaction_kind="durable_user_message",
        )
        spec = RenderObjectSpec(
            session_id=session_id,
            render_generation=generation_id,
            parser_revision="engine-parser-v2",
            ordering_revision="semantic-order-v2",
            machine_id="cinder",
            provider="claude",
            opaque_source_id="history.jsonl",
            source_epoch=source_epoch,
            source_envelope_id=source_envelope_id,
            records=(record,),
        )
        object_path = f"render-{position}.zst"
        decoded_by_path[object_path] = SimpleNamespace(spec=spec, object_hash=object_hash)
        order_key = json.dumps(
            [position, "cinder", "claude", "history.jsonl", str(source_epoch), position, 0],
            separators=(",", ":"),
        )
        manifests.append(
            {
                "object_path": object_path,
                "object_hash": object_hash,
                "source_envelope_id": source_envelope_id,
                "first_order_key": order_key,
                "last_order_key": order_key,
                "compressed_size": 64,
            }
        )

    class _Catalog:
        async def call(self, method, params, *, timeout_seconds=None):
            assert method == "storage.session.render_manifest.v2"
            assert params["anchor"] == "tail"
            assert params["limit"] == 32
            return {
                "found": True,
                "current_generation_id": str(generation_id),
                "generation": {"generation_id": str(generation_id), "event_count": 120},
                "abandoned_events": 0,
                "objects": manifests,
                "objects_truncated": False,
            }

    class _RenderPool:
        def __init__(self):
            self.reads = 0

        async def read_many(self, items, **kwargs):
            return [await self.read(object_path, object_hash, **kwargs) for object_path, object_hash in items]

        async def read(self, object_path, *_args, **_kwargs):
            self.reads += 1
            return decoded_by_path[object_path]

    class _RawPool:
        async def read(self, *_args, **_kwargs):
            raise AssertionError("settled ordinary Claude rows must not read raw companions")

    render_pool = _RenderPool()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: _Catalog())
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_pool)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: _RawPool())
    timing = storage_router.ServerTimingRecorder()

    page = await storage_router.read_storage_v2_session_events_page(
        session_id=session_id,
        owner_id="1",
        cursor=None,
        anchor="tail",
        limit=10,
        branch_mode="head",
        timing=timing,
    )

    assert render_pool.reads == 10
    assert [event["event_id"] for event in page["events"]] == [f"event-{position}" for position in range(111, 121)]
    assert page["branch_mode"] == "head"
    assert page["has_more"] is True
    assert "read_admission" in (timing.header_value() or "")
    assert "render_object_read" in (timing.header_value() or "")


@pytest.mark.asyncio
@pytest.mark.parametrize("anchor", ["start", "tail"])
async def test_storage_v2_abandoned_prose_has_generation_counts_and_full_head_pages(monkeypatch, anchor):
    from zerg.services.storage_v2_workspace import _workspace_envelope

    session_id, generation_id, source_epoch = uuid4(), uuid4(), uuid4()
    decoded_by_path = {}
    manifests = []
    for position in range(8):
        record = RenderRecord(
            event_id=f"event-{position}",
            order_time_us=position,
            source_position=position,
            event_subordinal=0,
            role="assistant",
            content_text=f"reply {position}",
            interaction_kind="provider_system",
            branch_kind=None if position in {1, 4, 7} else "abandoned",
        )
        object_hash, source_envelope_id = f"{position:064x}", f"{position + 1000:064x}"
        spec = RenderObjectSpec(
            session_id=session_id,
            render_generation=generation_id,
            parser_revision="engine-parser-v7",
            ordering_revision="semantic-order-v2",
            machine_id="cinder",
            provider="cursor",
            opaque_source_id="cursor/session",
            source_epoch=source_epoch,
            source_envelope_id=source_envelope_id,
            records=(record,),
        )
        object_path = f"render-{position}.zst"
        decoded_by_path[object_path] = SimpleNamespace(spec=spec, object_hash=object_hash)
        order_key = json.dumps([position, "cinder", "cursor", "cursor/session", str(source_epoch), position, 0])
        manifests.append(
            {
                "object_path": object_path,
                "object_hash": object_hash,
                "source_envelope_id": source_envelope_id,
                "first_order_key": order_key,
                "last_order_key": order_key,
            }
        )

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "storage.session.render_manifest.v2"
            after = json.loads(params["after_order_key"]) if params["after_order_key"] else None
            before = json.loads(params["before_order_key"]) if params["before_order_key"] else None
            selected = [
                item
                for item in manifests
                if (after is None or json.loads(item["last_order_key"]) > after)
                and (before is None or json.loads(item["first_order_key"]) < before)
            ]
            return {
                "found": True,
                "current_generation_id": str(generation_id),
                "generation": {"generation_id": str(generation_id), "event_count": 8},
                "abandoned_events": 5,
                "objects": selected if params["anchor"] == "start" else selected[::-1],
                "objects_truncated": False,
            }

    class RenderPool:
        async def read_many(self, items, **kwargs):
            return [await self.read(object_path, object_hash, **kwargs) for object_path, object_hash in items]

        async def read(self, object_path, *_args, **_kwargs):
            return decoded_by_path[object_path]

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: Catalog())
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: RenderPool())
    session = SimpleNamespace(
        provider="cursor",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=False, can_start_turn=False),
        model_dump=lambda **_kwargs: {"id": str(session_id)},
    )
    for branch_mode, expected_ids in (("head", [1, 4, 7]), ("all", list(range(8)))):
        cursor = None
        pages = []
        while True:
            page = await storage_router.read_storage_v2_session_events_page(
                session_id=session_id, owner_id="42", cursor=cursor, anchor=anchor, limit=2, branch_mode=branch_mode
            )
            workspace = _workspace_envelope(
                owner_id=42,
                session_id=session_id,
                session=session,
                session_commit_seq="1",
                branch_mode=branch_mode,
                anchor=anchor,
                cursor=cursor,
                storage={},
                page=page,
                receipts=[],
            )
            projection = workspace["projection"]
            assert projection["abandoned_events"] == 5
            assert projection["total"] == len(expected_ids)
            items = projection["items"]
            assert items
            if projection["has_more"]:
                assert len(items) == 2
                assert projection["next_cursor"] not in {None, cursor}
            for item in items:
                event = item["event"]
                committed = event["id"] in {"event-1", "event-4", "event-7"}
                assert event["is_head_branch"] is committed
                assert event["in_active_context"] is committed
            pages.append([item["event"]["id"] for item in items])
            assert len(pages) <= 4
            if not projection["has_more"]:
                assert projection["next_cursor"] is None
                break
            cursor = projection["next_cursor"]
        chronological = pages if anchor == "start" else pages[::-1]
        assert [event_id for items in chronological for event_id in items] == [f"event-{index}" for index in expected_ids]


@pytest.mark.asyncio
async def test_storage_v2_unknown_abandoned_count_requests_repair_instead_of_claiming_zero(monkeypatch):
    session_id, generation_id = uuid4(), uuid4()

    class Catalog:
        async def call(self, *_args, **_kwargs):
            return {
                "found": True,
                "current_generation_id": str(generation_id),
                "generation": {"generation_id": str(generation_id), "event_count": 1},
                "abandoned_events": None,
                "objects": [],
            }

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: Catalog())
    with pytest.raises(storage_router.HTTPException) as raised:
        await storage_router.read_storage_v2_session_events_page(
            session_id=session_id, owner_id="42", cursor=None, anchor="tail", limit=2, branch_mode="head"
        )
    assert raised.value.status_code == 503
    assert raised.value.detail["code"] == "branch_projection_pending"


@pytest.mark.asyncio
async def test_storage_v2_timeline_read_does_not_repair_stale_semantic_projection(monkeypatch):
    session_id = uuid4()
    generation_id = uuid4()

    class _Catalog:
        def __init__(self):
            self.timeline_calls = 0

        async def call(self, method, _params):
            assert method == "storage.session.timeline.list.v2"
            self.timeline_calls += 1
            return {
                "sessions": [
                    {
                        "session_id": str(session_id),
                        "semantic_projection_version": 0,
                        "current_render_generation": str(generation_id),
                    }
                ],
                "has_more": False,
                "commit_seq": "7",
                "observed_at": "2026-08-01T00:00:00+00:00",
            }

    catalog = _Catalog()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=42)
    app.dependency_overrides[require_single_tenant] = lambda: None

    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        response = await client.get("/agents/storage/v2/sessions")

    assert response.status_code == 200, response.text
    assert catalog.timeline_calls == 1
    assert response.json()["sessions"][0]["semantic_projection_version"] == 0


@pytest.mark.asyncio
async def test_storage_v2_envelope_is_accepted_before_worker_warmup_and_replayed(monkeypatch):
    tempdir = TemporaryDirectory(prefix="lh2-", dir="/tmp")
    root = Path(tempdir.name)
    database_path = root / "catalog.db"
    socket_path = root / "catalogd.sock"
    object_root = root / "objects"
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    catalog = CatalogClient(socket_path)
    workers = RawObjectWorkerPool(object_root, live_workers=1, repair_workers=1, queue_multiplier=1)
    render_workers = _InlineRenderPool(object_root)
    # The HTTP ingest must not depend on lifespan's optional warm-up call.
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    tenant_id = get_settings().archive_primary_tenant_id
    payload = _payload(
        tenant_id=tenant_id,
        machine_id="cinder",
        epoch=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"),
    )
    reset_pubsub_for_test()
    bus = get_pubsub()

    try:
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            capabilities = await client.get("/agents/storage/v2/capabilities")
            assert capabilities.status_code == 200
            assert capabilities.json()["cutover"] is True
            assert capabilities.json()["tenant_id"] == tenant_id
            assert capabilities.json()["machine_id"] == "cinder"

            sent_ms = int(datetime.now(UTC).timestamp() * 1000)
            response = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={
                    "X-Longhouse-Storage-Lane": "live",
                    # engine/src/ship_trace.rs: engine wall-clock stamps and its last network round trip.
                    "X-Longhouse-Ship-Trace": f"v1 o={sent_ms - 50} l={sent_ms - 40} q={sent_ms - 35} s={sent_ms - 30} t={sent_ms} n=40",
                },
            )
            assert response.status_code == 200, response.text
            # The engine subtracts the server's own time from its round trip.
            assert float(response.headers["X-Longhouse-Server-Ms"]) >= 0
            with (
                bus.subscribe(topic_session(payload["session_id"]), since_seq=0) as session_sub,
                bus.subscribe(TOPIC_TIMELINE, since_seq=0) as timeline_sub,
            ):
                # The subscriptions intentionally replay from the beginning:
                # the commit happened before they attached, and the replay
                # buffer is the proof that both fan-out lanes received the
                # same durable-content wake.
                session_msg = await session_sub.next_message(timeout=0.1)
                timeline_msg = await timeline_sub.next_message(timeout=0.1)
            assert session_msg is not None
            assert timeline_msg is not None
            # The latency trace rides only on the session's own wake.
            session_payload = dict(session_msg.payload)
            trace = session_payload.pop("trace")
            # Only the session's own wake names its commit, and whether it carries the rows.
            commit_fields = {key: session_payload.pop(key) for key in ("transcript_revision", "catalog_commit_seq", "rows_skipped")}
            assert commit_fields["catalog_commit_seq"] == commit_fields["transcript_revision"] > 0
            assert commit_fields["rows_skipped"] == "new_transcript"
            assert trace["commit_seq"] == commit_fields["catalog_commit_seq"]
            assert trace["records"] == len(payload["records"])
            assert trace["body_bytes"] == len(response.request.content)
            assert trace["stored_bytes"] > 0 and trace["raw_bytes"] > 0
            assert trace["e"] == 40.0 and trace["u"] == 20.0 and trace["s"] >= 0
            assert session_payload == timeline_msg.payload
            assert session_msg.payload["kind"] == "ingest"
            assert session_msg.payload["source"] == "storage_v2"
            assert session_msg.payload["events_inserted"] == 2
            receipt = response.json()
            assert receipt == {
                "v": 2,
                "envelope_id": payload["expected_envelope_id"],
                "object_hash": receipt["object_hash"],
                "commit_seq": "1",
                "raw_state": "durable",
                "render_state": "ready",
                "media_state": "complete",
                "missing_media_hashes": [],
            }
            semantic_claim = await catalog.call(
                "projector.state.claim.v2",
                {
                    "projector": "semantic-v2",
                    "worker_id": "semantic-test",
                    "claim_token": str(uuid4()),
                    "now": datetime.now(UTC).isoformat(),
                    "lease_seconds": 60,
                    "limit": 10,
                },
            )
            assert semantic_claim["claimed"] == []

            replay = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert replay.status_code == 200
            assert replay.json() == receipt

            monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "1")
            repair_replay = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "repair"},
            )
            assert repair_replay.status_code == 200
            assert repair_replay.json() == receipt
            monkeypatch.delenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING")

            epoch_manifest = await client.get(f"/agents/storage/v2/source-epochs/{payload['source_epoch']}/manifest")
            assert epoch_manifest.status_code == 200, epoch_manifest.text
            manifest_payload = epoch_manifest.json()
            assert manifest_payload["v"] == 2
            assert manifest_payload["source_epoch"]["machine_id"] == "cinder"
            assert manifest_payload["source_epoch"]["accepted_through"] == str(len(b"hello\n"))
            assert [item["envelope_id"] for item in manifest_payload["objects"]] == [payload["expected_envelope_id"]]

            timeline = await client.get("/agents/storage/v2/sessions")
            assert timeline.status_code == 200, timeline.text
            assert [row["session_id"] for row in timeline.json()["sessions"]] == [payload["session_id"]]
            assert timeline.json()["sessions"][0]["raw_state"] == "durable"

            raw_page = await client.get(f"/agents/storage/v2/sessions/{payload['session_id']}/raw")
            assert raw_page.status_code == 200, raw_page.text
            assert raw_page.json()["object"]["envelope_id"] == payload["expected_envelope_id"]
            assert base64.b64decode(raw_page.json()["records"][0]["data_b64"]) == b"hello\n"
            assert raw_page.json()["has_more"] is False

            detail = await client.get(f"/agents/storage/v2/sessions/{payload['session_id']}/events?limit=1")
            assert detail.status_code == 200, detail.text
            page = detail.json()
            assert page["generation_id"] == payload["render"]["generation_id"]
            assert page["events"][0]["event_id"] == "user-1"
            assert page["events"][0]["content_text"] == "hello"
            assert page["events"][0]["raw_locator"]["source_envelope_id"] == payload["expected_envelope_id"]
            assert page["has_more"] is True
            assert page["next_cursor"]
            second = await client.get(
                f"/agents/storage/v2/sessions/{payload['session_id']}/events",
                params={"cursor": page["next_cursor"], "limit": 1},
            )
            assert second.status_code == 200, second.text
            assert second.json()["events"][0]["event_id"] == "assistant-1"
            assert second.json()["has_more"] is False

            tail = await client.get(
                f"/agents/storage/v2/sessions/{payload['session_id']}/events",
                params={"anchor": "tail", "limit": 1},
            )
            assert tail.status_code == 200, tail.text
            assert tail.json()["events"][0]["event_id"] == "assistant-1"
            assert tail.json()["has_more"] is True
            older = await client.get(
                f"/agents/storage/v2/sessions/{payload['session_id']}/events",
                params={"anchor": "tail", "cursor": tail.json()["next_cursor"], "limit": 1},
            )
            assert older.status_code == 200, older.text
            assert older.json()["events"][0]["event_id"] == "user-1"
            assert older.json()["has_more"] is False

            stale_cursor = render_detail_cursor_token(
                RenderDetailCursor(
                    session_id=UUID(payload["session_id"]),
                    render_generation=uuid4(),
                    order_time_us=1_720_780_400_000_000,
                    machine_id="cinder",
                    provider="codex",
                    opaque_source_id="history.jsonl",
                    source_epoch=UUID(payload["source_epoch"]),
                    source_position=0,
                    event_subordinal=0,
                )
            )
            stale = await client.get(
                f"/agents/storage/v2/sessions/{payload['session_id']}/events",
                params={"cursor": stale_cursor},
            )
            assert stale.status_code == 409
            assert stale.json()["detail"]["code"] == "stale_generation"
            assert stale.json()["detail"]["details"]["current_generation_id"] == payload["render"]["generation_id"]

            # A served cursor names its row. After a rebuild (another
            # generation) it reads on from where that row stands, and only
            # while the same row stands there.
            first_cursor = decode_render_detail_cursor_token(page["events"][0]["cursor"])
            assert first_cursor.event_tag == render_event_tag("user-1")
            older_generation = replace(first_cursor, render_generation=uuid4())
            carried = await client.get(
                f"/agents/storage/v2/sessions/{payload['session_id']}/events",
                params={"cursor": render_detail_cursor_token(older_generation), "limit": 1},
            )
            assert carried.status_code == 200, carried.text
            assert carried.json()["generation_id"] == payload["render"]["generation_id"]
            assert [event["event_id"] for event in carried.json()["events"]] == ["assistant-1"]
            backwards = await client.get(
                f"/agents/storage/v2/sessions/{payload['session_id']}/events",
                params={
                    "anchor": "tail",
                    "cursor": render_detail_cursor_token(
                        replace(decode_render_detail_cursor_token(tail.json()["next_cursor"]), render_generation=uuid4())
                    ),
                    "limit": 1,
                },
            )
            assert backwards.status_code == 200, backwards.text
            assert [event["event_id"] for event in backwards.json()["events"]] == ["user-1"]
            # Another row at that place (a rebuild that renumbered rows) is refused as before.
            moved = await client.get(
                f"/agents/storage/v2/sessions/{payload['session_id']}/events",
                params={"cursor": render_detail_cursor_token(replace(older_generation, event_tag=render_event_tag("someone-else")))},
            )
            assert moved.status_code == 409
            assert moved.json()["detail"]["code"] == "stale_generation"

        manifest = await catalog.call(
            "storage.raw_object.exists.batch.v2",
            {"envelope_ids": [payload["expected_envelope_id"]]},
        )
        session = await catalog.call(
            "storage.session.read.v2",
            {"session_id": payload["session_id"]},
        )
        assert session["session"]["owner_id"] == "1"
        assert session["session"]["project"] == "longhouse"
        assert session["session"]["current_render_generation"] == payload["render"]["generation_id"]
        raw = manifest["objects"][0]
        decoded = read_raw_object(
            object_root,
            f"raw/v2/{raw['object_hash'][:2]}/{raw['object_hash']}.zst",
            expected_object_hash=raw["object_hash"],
        )
        assert decoded.envelope_id == payload["expected_envelope_id"]
    finally:
        reset_pubsub_for_test()
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
async def test_console_provisional_preview_converges_to_one_durable_storage_event(monkeypatch):
    tempdir = TemporaryDirectory(prefix="lh2-console-convergence-", dir="/tmp")
    root = Path(tempdir.name)
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    catalog = CatalogClient(root / "catalogd.sock")
    workers = RawObjectWorkerPool(root / "objects", live_workers=1, repair_workers=1, queue_multiplier=1)
    render_workers = _InlineRenderPool(root / "objects")
    await workers.start()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    tenant_id = get_settings().archive_primary_tenant_id
    session_id = uuid4()
    thread_id = uuid4()
    now = datetime.now(UTC).replace(microsecond=0)
    payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
    payload["session_id"] = str(session_id)
    payload["session"].update(
        started_at=(now - timedelta(minutes=1)).isoformat(),
        last_activity_at=(now + timedelta(seconds=1)).isoformat(),
        origin_kind="console",
        launch_actor="user",
        launch_surface="console",
    )

    try:
        await catalog.call(
            "session.console.create.v2",
            {
                "session": {
                    "session_id": str(session_id),
                    "thread_id": str(thread_id),
                    "owner_id": 1,
                    "provider": "codex",
                    "device_id": "cinder",
                    "cwd": "/workspace/longhouse",
                    "project": "longhouse",
                    "launch_surface": "console",
                    "started_at": (now - timedelta(minutes=1)).isoformat(),
                }
            },
        )
        await catalog.call(
            "session.runtime.apply.v2",
            {
                "events": [
                    {
                        "runtime_key": f"codex:{session_id}",
                        "session_id": str(session_id),
                        "thread_id": str(thread_id),
                        "run_id": str(uuid4()),
                        "provider": "codex",
                        "device_id": "cinder",
                        "source": "codex_console_live",
                        "kind": "progress_signal",
                        "occurred_at": now.isoformat(),
                        "dedupe_key": f"preview:{session_id}:1",
                        "payload": {
                            "progress_kind": "bridge_live_transcript_delta",
                            "live_text": "world",
                            "thread_id": str(thread_id),
                            "turn_id": "turn-1",
                            "seq": 1,
                            "turn_completed": True,
                        },
                    }
                ]
            },
        )
        provisional = await catalog.call(
            "session.read.v2",
            {"session_id": str(session_id)},
        )
        assert provisional.get("found") is True, provisional
        assert provisional["facts"]["live_preview"] is not None, provisional
        assert provisional["facts"]["live_preview"]["preview_text"] == "world"

        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            committed = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert committed.status_code == 200, committed.text
            receipt = committed.json()

            converged = await catalog.call(
                "session.read.v2",
                {"session_id": str(session_id)},
            )
            assert converged["facts"]["live_preview"] is None

            detail = await client.get(f"/agents/storage/v2/sessions/{session_id}/events?limit=20")
            assert detail.status_code == 200, detail.text
            assistant = [event for event in detail.json()["events"] if event["role"] == "assistant" and event["content_text"] == "world"]
            assert len(assistant) == 1

            replay = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert replay.status_code == 200, replay.text
            assert replay.json() == receipt
            replayed_detail = await client.get(f"/agents/storage/v2/sessions/{session_id}/events?limit=20")
            assert replayed_detail.status_code == 200, replayed_detail.text
            replayed_assistant = [
                event for event in replayed_detail.json()["events"] if event["role"] == "assistant" and event["content_text"] == "world"
            ]
            assert len(replayed_assistant) == 1
    finally:
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
async def test_storage_v2_first_claude_effort_envelope_is_admitted(monkeypatch):
    tempdir = TemporaryDirectory(prefix="lh2-claude-effort-", dir="/tmp")
    root = Path(tempdir.name)
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    catalog = CatalogClient(root / "catalogd.sock")
    workers = RawObjectWorkerPool(root / "objects", live_workers=1, repair_workers=1, queue_multiplier=1)
    render_workers = _InlineRenderPool(root / "objects")
    await workers.start()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    tenant_id = get_settings().archive_primary_tenant_id
    payload = _claude_effort_payload(
        tenant_id=tenant_id,
        machine_id="cinder",
        epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
    )

    try:
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            response = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert response.status_code == 200, response.text
            receipt = response.json()
            assert receipt["raw_state"] == "durable"
            assert receipt["render_state"] == "ready"

            semantic_claim = await catalog.call(
                "projector.state.claim.v2",
                {
                    "projector": "semantic-v2",
                    "worker_id": "semantic-test",
                    "claim_token": str(uuid4()),
                    "now": datetime.now(UTC).isoformat(),
                    "lease_seconds": 60,
                    "limit": 10,
                },
            )
            assert [row["session_id"] for row in semantic_claim["claimed"]] == [payload["session_id"]]

            detail = await client.get(f"/agents/storage/v2/sessions/{payload['session_id']}/events?limit=20")
            assert detail.status_code == 200, detail.text
            events = {event["event_id"]: event for event in detail.json()["events"]}
            assert set(events) == {"real-user", "assistant"}
            assert events["assistant"]["role"] == "assistant"

        render_manifest = await catalog.call(
            "storage.session.render_manifest.v2",
            {
                "session_id": payload["session_id"],
                "owner_id": "1",
                "generation_id": None,
                "anchor": "start",
                "after_order_key": None,
                "before_order_key": None,
                "limit": 20,
            },
        )
        render_item = render_manifest["objects"][0]
        rendered = read_render_object(
            root / "objects",
            render_item["object_path"],
            expected_object_hash=render_item["object_hash"],
        )
        kinds = {record.event_id: record.interaction_kind for record in rendered.spec.records}
        assert kinds["command"] == "local_control"
        assert kinds["stdout"] == "local_control_output"
        assert kinds["real-user"] == "durable_user_message"

        session = await catalog.call("storage.session.read.v2", {"session_id": payload["session_id"]})
        assert session["session"]["owner_id"] == "1"
        assert session["session"]["user_messages"] == 1
        assert session["session"]["assistant_messages"] == 1
        assert session["session"]["first_user_message_preview"] == "Build the real feature after the effort command."
    finally:
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
async def test_storage_v2_serves_an_omp_background_job_result(monkeypatch):
    """A steered OMP session backgrounds its command; the result must be served.

    OMP moves a running bash command to a background job when a message arrives.
    The tool row then says only "Backgrounded early ... the command keeps
    running", and the command's real output reaches the model later as a native
    ``custom_message`` (``async-result``). It used to be stored as scaffolding
    and never served, so a viewer saw an unfinished tool and a second reply
    without its cause.
    """

    tempdir = TemporaryDirectory(prefix="lh2-omp-background-", dir="/tmp")
    root = Path(tempdir.name)
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    catalog = CatalogClient(root / "catalogd.sock")
    workers = RawObjectWorkerPool(root / "objects", live_workers=1, repair_workers=1, queue_multiplier=1)
    render_workers = _InlineRenderPool(root / "objects")
    await workers.start()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    payload = _omp_background_job_payload(
        tenant_id=get_settings().archive_primary_tenant_id,
        machine_id="cinder",
        epoch=UUID("018f0c3a-7b2d-7f10-8a11-523456789abc"),
    )

    try:
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            response = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert response.status_code == 200, response.text
            assert response.json()["render_state"] == "ready"

            detail = await client.get(f"/agents/storage/v2/sessions/{payload['session_id']}/events?limit=50")
            assert detail.status_code == 200, detail.text
            served = detail.json()["events"]

        by_id = {event["event_id"]: event for event in served}

        # The background job's result is a served, ordered row: after the reply
        # it did not cause and before the reply that answers it.
        notice = by_id["1b42bcbc"]
        assert notice["role"] == "system"
        assert notice["interaction_kind"] == "provider_notification"
        assert notice["content_text"] == (
            "Background job bg_1 has completed.\nSMOKE-STEP-1\nSMOKE-STEP-2\nSMOKE-STEP-3\nWall time: 180.02 seconds"
        )
        order = [event["event_id"] for event in served]
        assert order.index("bb8ae34b") < order.index("1b42bcbc") < order.index("4c33c565-text-1")
        assert notice["raw_locator"]["raw_record_ordinal"] == 9

        # The backgrounded tool keeps its call/result pair, so a client still
        # pairs the row by tool_call_id; nothing was rewritten to hide it.
        call, result = by_id["3ac85701"], by_id["530d1202"]
        assert call["tool_call_id"] == result["tool_call_id"]
        assert "Backgrounded early" in result["tool_output_text"]

        # Only the provider-displayed message joined the transcript. Model and
        # thinking-level changes, and lifecycle records, are separate rows that
        # stay unserved; reasoning keeps its own kind.
        assert "5ab7d6cf" not in by_id and "9246a85f" not in by_id
        assert "1a5b636e" not in by_id and "c42f6a86" not in by_id
        assert by_id["4c33c565"]["interaction_kind"] == "provider_reasoning"
        assert {event["event_id"] for event in served if event["role"] == "system"} == {"1b42bcbc", "4c33c565"}

        # It is provider output, not something the user said or the model wrote.
        session = await catalog.call("storage.session.read.v2", {"session_id": payload["session_id"]})
        assert session["session"]["user_messages"] == 3
        assert session["session"]["first_user_message_preview"].startswith("Run exactly these bash steps")
    finally:
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
async def test_storage_v2_serves_full_and_micro_compaction_boundaries(monkeypatch):
    """Full and micro compaction boundaries are served with cursor pagination."""

    tempdir = TemporaryDirectory(prefix="lh2-compaction-", dir="/tmp")
    root = Path(tempdir.name)
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    catalog = CatalogClient(root / "catalogd.sock")
    workers = RawObjectWorkerPool(root / "objects", live_workers=1, repair_workers=1, queue_multiplier=1)
    render_workers = _InlineRenderPool(root / "objects")
    await workers.start()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None

    tenant_id = get_settings().archive_primary_tenant_id
    session_id = str(uuid4())
    epoch = UUID("018f0c3a-7b2d-7f10-8a11-723456789abc")
    raw_values = (
        {"type": "user", "message": {"role": "user", "content": "First question"}},
        {"type": "system", "subtype": "microcompact_boundary", "content": "Context microcompacted"},
        {
            "type": "system",
            "subtype": "compact_boundary",
            "content": "Conversation compacted",
            "compactMetadata": {"trigger": "auto", "preTokens": 155708},
        },
        {"type": "assistant", "message": {"role": "assistant", "content": "After compaction"}},
    )
    raw_records: list[tuple[int, bytes]] = []
    position = 0
    for value in raw_values:
        data = json.dumps(value, separators=(",", ":")).encode("utf-8") + b"\n"
        raw_records.append((position, data))
        position += len(data)
    payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=epoch)
    payload["provider"] = "claude"
    payload["session_id"] = session_id
    payload["range_end"] = position
    payload["records"] = [
        {"source_position": source_position, "data_b64": base64.b64encode(data).decode("ascii")} for source_position, data in raw_records
    ]
    payload["render"]["records"] = [
        {
            "event_id": "u-1",
            "order_time_us": 1_720_780_400_000_001,
            "source_position": raw_records[0][0],
            "event_subordinal": 0,
            "role": "user",
            "content_text": "First question",
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": 0,
        },
        {
            "event_id": "sys-micro",
            "order_time_us": 1_720_780_400_000_002,
            "source_position": raw_records[1][0],
            "event_subordinal": 0,
            "role": "system",
            "content_text": "Context microcompacted",
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": 1,
        },
        {
            "event_id": "sys-compact",
            "order_time_us": 1_720_780_400_000_003,
            "source_position": raw_records[2][0],
            "event_subordinal": 0,
            "role": "system",
            "content_text": "Conversation compacted [trigger=auto pre_tokens=155708]",
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": 2,
        },
        {
            "event_id": "a-2",
            "order_time_us": 1_720_780_400_000_004,
            "source_position": raw_records[3][0],
            "event_subordinal": 0,
            "role": "assistant",
            "content_text": "After compaction",
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "thread_id": None,
            "branch_kind": None,
            "raw_record_ordinal": 3,
        },
    ]
    identity = EnvelopeIdentity(
        tenant_id=tenant_id,
        machine_id="cinder",
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=epoch,
        range_kind="byte_offset",
        range_start=0,
        range_end=position,
        record_hashes=hash_records(tuple(data for _source_position, data in raw_records)),
    )
    payload["expected_envelope_id"] = envelope_id(identity)

    try:
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            response = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert response.status_code == 200, response.text

            page1 = await client.get(f"/agents/storage/v2/sessions/{session_id}/events?limit=3&anchor=start")
            assert page1.status_code == 200, page1.text
            body1 = page1.json()
            assert [event["event_id"] for event in body1["events"]] == ["u-1", "sys-micro", "sys-compact"]
            assert body1["events"][1]["role"] == "system"
            assert body1["events"][1]["interaction_kind"] == "compaction_boundary"
            assert body1["events"][2]["role"] == "system"
            assert body1["events"][2]["interaction_kind"] == "compaction_boundary"
            assert body1["has_more"] is True

            page2 = await client.get(f"/agents/storage/v2/sessions/{session_id}/events?limit=3&anchor=start&cursor={body1['next_cursor']}")
            assert page2.status_code == 200, page2.text
            assert [event["event_id"] for event in page2.json()["events"]] == ["a-2"]

        session = await catalog.call("storage.session.read.v2", {"session_id": session_id})
        assert session["session"]["user_messages"] == 1
        assert session["session"]["assistant_messages"] == 1
        assert session["session"]["first_user_message_preview"] == "First question"
    finally:
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
async def test_storage_v2_media_must_be_durable_before_complete_receipt(monkeypatch):
    tempdir = TemporaryDirectory(prefix="lh2-media-", dir="/tmp")
    root = Path(tempdir.name)
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    catalog = CatalogClient(root / "catalogd.sock")
    workers = RawObjectWorkerPool(root / "objects", live_workers=1, repair_workers=1, queue_multiplier=1)
    render_workers = _InlineRenderPool(root / "objects")
    await workers.start()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    tenant_id = get_settings().archive_primary_tenant_id
    payload = _payload(
        tenant_id=tenant_id,
        machine_id="cinder",
        epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
        data=b"media-ref\n",
    )
    media_bytes = b"\x89PNG\r\n\x1a\nexact-media"
    media_hash = hashlib.sha256(media_bytes).hexdigest()
    payload["media"] = [
        {
            "sha256": media_hash,
            "source_position": 0,
            "ref_key": f"inline_data_url:0:{'a' * 64}:0",
            "availability": "available",
        }
    ]

    try:
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            premature = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert premature.status_code == 409, premature.text
            assert premature.json()["detail"]["code"] == "media_unavailable"

            claim = await client.post(
                "/agents/storage/v2/media/claims",
                json={"items": [{"sha256": media_hash, "mime_type": "image/png", "byte_size": len(media_bytes)}]},
            )
            assert claim.status_code == 200
            assert claim.json() == {"needed": [media_hash], "present": [], "rejected": []}

            bad_upload = await client.put(
                f"/agents/storage/v2/media/{media_hash}",
                content=b"wrong",
                headers={"Content-Type": "image/png", "X-Longhouse-Storage-Lane": "live"},
            )
            assert bad_upload.status_code == 422

            # Only raster images are media: SVG and anything else that can
            # carry markup is refused before the body is read.
            for refused_type in ("image/svg+xml", "text/html", "application/octet-stream"):
                refused = await client.put(
                    f"/agents/storage/v2/media/{media_hash}",
                    content=media_bytes,
                    headers={"Content-Type": refused_type, "X-Longhouse-Storage-Lane": "live"},
                )
                assert refused.status_code == 415, (refused_type, refused.text)
                assert refused.json()["detail"]["code"] == "unsupported_media_type"

            upload = await client.put(
                f"/agents/storage/v2/media/{media_hash}",
                content=media_bytes,
                headers={"Content-Type": "image/png", "X-Longhouse-Storage-Lane": "live"},
            )
            assert upload.status_code == 200, upload.text
            assert upload.json()["sha256"] == media_hash

            monkeypatch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "1")
            repair_replay = await client.put(
                f"/agents/storage/v2/media/{media_hash}",
                content=media_bytes,
                headers={"Content-Type": "image/png", "X-Longhouse-Storage-Lane": "repair"},
            )
            assert repair_replay.status_code == 200, repair_replay.text
            assert repair_replay.json()["created"] is False

            # Admission guards the shared archive filesystem, so a caller cannot
            # buy itself past the ceiling by labelling its own traffic "live".
            live_bytes = b"live-lane-is-still-governed-by-storage-admission"
            live_hash = hashlib.sha256(live_bytes).hexdigest()
            live_upload = await client.put(
                f"/agents/storage/v2/media/{live_hash}",
                content=live_bytes,
                headers={"Content-Type": "image/png", "X-Longhouse-Storage-Lane": "live"},
            )
            assert live_upload.status_code == 503, live_upload.text
            assert live_upload.json()["detail"]["code"] == "historical_admission_paused"
            assert live_upload.headers["X-Longhouse-Storage-Lane"] == "live"
            monkeypatch.delenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING")

            # Imported history stops at the import budget (transcript and media
            # bytes, the ceiling over DISK_CEILING_MULTIPLE); live work and unmarked repair
            # traffic are held only to the ceiling.
            import zerg.services.storage_telemetry_snapshot as telemetry

            with monkeypatch.context() as budget_patch:
                budget_patch.setenv("LONGHOUSE_TENANT_STORED_BYTES_CEILING", "1000")
                budget_patch.setattr(
                    telemetry,
                    "get_storage_telemetry_snapshot",
                    lambda: SimpleNamespace(fresh=True, last_error=None, total_stored_bytes=600, history_source_bytes=600),
                )
                budget_bytes = b"history-stops-at-the-import-budget"
                budget_hash = hashlib.sha256(budget_bytes).hexdigest()
                history_headers = {
                    "Content-Type": "image/png",
                    "X-Longhouse-Storage-Lane": "repair",
                    "X-Longhouse-Import": "history",
                }
                refused_history = await client.put(f"/agents/storage/v2/media/{budget_hash}", content=budget_bytes, headers=history_headers)
                assert refused_history.status_code == 503, refused_history.text
                refusal = refused_history.json()["detail"]
                assert refusal["code"] == "historical_admission_paused"
                assert refusal["details"]["reason"] == "import_budget_reached"
                assert refusal["details"]["stored_ceiling_bytes"] == 400
                assert refused_history.headers["Retry-After"] == "900"
                for lane, extra in (("live", {"X-Longhouse-Import": "history"}), ("repair", {})):
                    allowed = await client.put(
                        f"/agents/storage/v2/media/{budget_hash}",
                        content=budget_bytes,
                        headers={"Content-Type": "image/png", "X-Longhouse-Storage-Lane": lane, **extra},
                    )
                    assert allowed.status_code == 200, (lane, allowed.text)

                # Overshoot guard: while the telemetry snapshot stays frozen at
                # 100 bytes (budget 400), locally committed bytes + incoming
                # payload size still stop history before it can blow past the
                # budget within the 15 s refresh window.
                budget_patch.setattr(
                    telemetry,
                    "get_storage_telemetry_snapshot",
                    lambda: SimpleNamespace(
                        fresh=True,
                        last_error=None,
                        total_stored_bytes=100,
                        history_source_bytes=100,
                        refreshed_at_monotonic=500.0,
                    ),
                )
                first_chunk = b"a" * 250
                first_hash = hashlib.sha256(first_chunk).hexdigest()
                first_put = await client.put(
                    f"/agents/storage/v2/media/{first_hash}",
                    content=first_chunk,
                    headers=history_headers,
                )
                assert first_put.status_code == 200, first_put.text

                second_chunk = b"b" * 250
                second_hash = hashlib.sha256(second_chunk).hexdigest()
                second_put = await client.put(
                    f"/agents/storage/v2/media/{second_hash}",
                    content=second_chunk,
                    headers=history_headers,
                )
                assert second_put.status_code == 503, second_put.text
                second_detail = second_put.json()["detail"]
                assert second_detail["details"]["reason"] == "import_budget_reached"
                assert second_detail["details"]["stored_bytes"] == 350

                # Once a newer snapshot lands with room below the budget, the
                # local delta resets and history resumes.
                budget_patch.setattr(
                    telemetry,
                    "get_storage_telemetry_snapshot",
                    lambda: SimpleNamespace(
                        fresh=True,
                        last_error=None,
                        total_stored_bytes=150,
                        history_source_bytes=150,
                        refreshed_at_monotonic=515.0,
                    ),
                )
                resumed_put = await client.put(
                    f"/agents/storage/v2/media/{second_hash}",
                    content=second_chunk,
                    headers=history_headers,
                )
                assert resumed_put.status_code == 200, resumed_put.text

            alias_claim = await client.post(
                "/agents/storage/v2/media/claims",
                json={
                    "items": [
                        {
                            "sha256": media_hash,
                            "mime_type": "image/jpeg",
                            "byte_size": len(media_bytes),
                        }
                    ]
                },
            )
            # An uploaded blob does not become visible to claims until an owned
            # session envelope references it.
            assert alias_claim.json() == {"needed": [media_hash], "present": [], "rejected": []}

            committed = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert committed.status_code == 200, committed.text
            receipt = committed.json()
            assert receipt["media_state"] == "complete"
            assert receipt["missing_media_hashes"] == []

            replay = await client.post(
                "/agents/storage/v2/envelopes",
                json=payload,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert replay.json() == receipt

            head = await client.head(f"/agents/storage/v2/media/{media_hash}")
            assert head.status_code == 200
            assert head.headers["content-length"] == str(len(media_bytes))
            fetched = await client.get(f"/agents/storage/v2/media/{media_hash}/blob")
            assert fetched.status_code == 200
            assert fetched.content == media_bytes
            for response in (head, fetched):
                assert response.headers["content-type"] == "image/png"
                assert response.headers["x-content-type-options"] == "nosniff"
                assert response.headers["content-security-policy"] == storage_router.MEDIA_CONTENT_SECURITY_POLICY
                assert "content-disposition" not in response.headers

            manifest = await catalog.call(
                "storage.media.read.v2",
                {"media_hash": media_hash, "session_id": payload["session_id"], "owner_id": "1", "limit": 10},
            )
            assert manifest["media"]["state"] == "present"
            assert manifest["refs"][0]["envelope_id"] == payload["expected_envelope_id"]
    finally:
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
async def test_storage_v2_rejects_identity_mismatch_before_catalog_work(monkeypatch):
    class ForbiddenCatalog:
        async def call(self, *_args, **_kwargs):
            raise AssertionError("identity mismatch reached catalogd")

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: ForbiddenCatalog())
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", _AdmissionOnlyPool)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", _AdmissionOnlyPool)
    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    payload = _payload(
        tenant_id=get_settings().archive_primary_tenant_id,
        machine_id="other-machine",
        epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
    )
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        response = await client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )
    assert response.status_code == 403
    assert response.json()["detail"]["code"] == "identity_mismatch"


@pytest.mark.asyncio
async def test_storage_v2_conflicting_new_epoch_is_rejected_before_parse_seal_or_writer(monkeypatch):
    tempdir = TemporaryDirectory(prefix="lh2-precheck-", dir="/tmp")
    root = Path(tempdir.name)
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    catalog = CatalogClient(root / "catalogd.sock")
    object_root = root / "objects"
    workers = RawObjectWorkerPool(object_root, live_workers=1, repair_workers=1, queue_multiplier=1)
    render_workers = _InlineRenderPool(object_root)
    await workers.start()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)
    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    tenant_id = get_settings().archive_primary_tenant_id
    first = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"))
    second = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=UUID("018f0c3a-7b2d-7f10-8a11-523456789abc"))
    try:
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            accepted = await client.post("/agents/storage/v2/envelopes", json=first, headers={"X-Longhouse-Storage-Lane": "live"})
            assert accepted.status_code == 200, accepted.text
            files_before = sorted(path for path in object_root.rglob("*") if path.is_file())
            writer_before = ((await catalog.call("ping.v2")).get("writer_stats") or {}).get("labels") or {}
            commits_before = (writer_before.get("storage.raw_object.commit.v2") or {}).get("n", 0)
            seals: list[object] = []
            real_seal = workers.seal

            async def counting_seal(*args, **kwargs):
                seals.append(args)
                return await real_seal(*args, **kwargs)

            monkeypatch.setattr(workers, "seal", counting_seal)

            rejected = await client.post("/agents/storage/v2/envelopes", json=second, headers={"X-Longhouse-Storage-Lane": "live"})

        assert rejected.status_code == 409, rejected.text
        detail = rejected.json()["detail"]
        assert detail["code"] == "source_epoch_conflict"
        assert detail["details"] == {
            "reason": "another_epoch_is_already_open_for_this_source",
            "open_source_epochs": [first["source_epoch"]],
        }
        assert seals == []
        assert sorted(path for path in object_root.rglob("*") if path.is_file()) == files_before
        writer_after = ((await catalog.call("ping.v2")).get("writer_stats") or {}).get("labels") or {}
        assert (writer_after.get("storage.raw_object.commit.v2") or {}).get("n", 0) == commits_before
        assert set(writer_after) == set(writer_before)
    finally:
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
async def test_storage_v2_source_resume_reports_the_open_epoch_and_prefix_evidence(monkeypatch):
    tempdir = TemporaryDirectory(prefix="lh2-resume-", dir="/tmp")
    root = Path(tempdir.name)
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    catalog = CatalogClient(root / "catalogd.sock")
    object_root = root / "objects"
    workers = RawObjectWorkerPool(object_root, live_workers=1, repair_workers=1, queue_multiplier=1)
    render_workers = _InlineRenderPool(object_root)
    await workers.start()
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)
    machine = {"id": "cinder"}
    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id=machine["id"], owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    tenant_id = get_settings().archive_primary_tenant_id
    payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"))
    asked = {"provider": "codex", "opaque_source_id": "history.jsonl", "range_kind": "byte_offset"}
    try:
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            capabilities = (await client.get("/agents/storage/v2/capabilities")).json()
            assert capabilities["source_resume_path"] == "/api/agents/storage/v2/sources/resume"

            empty = await client.post("/agents/storage/v2/sources/resume", json={"sources": [asked]})
            assert empty.status_code == 200, empty.text
            assert empty.json()["sources"] == [{**asked, "found": False, "reason": "no_open_epoch"}]

            accepted = await client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
            assert accepted.status_code == 200, accepted.text

            found = await client.post(
                "/agents/storage/v2/sources/resume",
                json={"sources": [asked, {**asked, "opaque_source_id": "other.jsonl"}]},
            )
            assert found.status_code == 200, found.text
            first, other = found.json()["sources"]
            assert first["found"] is True
            assert first["source_epoch"]["source_epoch"] == payload["source_epoch"]
            assert first["source_epoch"]["accepted_through"] == str(len(b"hello\n"))
            assert first["source_epoch"]["predecessor_source_epoch"] is None
            assert first["session_id"] == payload["session_id"]
            for key in ("first_object", "last_object"):
                assert (first[key]["range_start"], first[key]["range_end"], first[key]["record_count"]) == ("0", "6", 1)
            import hashlib

            assert first["last_object"]["record_hashes_hash"] == hashlib.sha256(hashlib.sha256(b"hello\n").digest()).hexdigest()
            assert other["found"] is False

            # Another machine's token sees nothing of this machine's source.
            machine["id"] = "laptop"
            hidden = await client.post("/agents/storage/v2/sources/resume", json={"sources": [asked]})
            assert hidden.json()["sources"][0]["found"] is False

            bad = await client.post("/agents/storage/v2/sources/resume", json={"sources": []})
            assert bad.status_code == 422
    finally:
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
async def test_storage_v2_busy_lane_returns_typed_backpressure(monkeypatch):
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", _BusyPool)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", _AdmissionOnlyPool)
    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    payload = _payload(
        tenant_id=get_settings().archive_primary_tenant_id,
        machine_id="cinder",
        epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
    )
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        response = await client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "repair"},
        )
    assert response.status_code == 503
    assert response.json()["detail"]["code"] == "storage_lane_busy"
    assert response.headers["x-longhouse-storage-backpressure"] == "storage_lane_busy"
    assert response.headers["x-longhouse-storage-lane"] == "repair"
    assert response.headers["retry-after"] == "5"


@pytest.mark.asyncio
async def test_storage_v2_repair_disk_watermark_returns_typed_backpressure(monkeypatch):
    class Catalog:
        async def call(self, method, _params, **_kwargs):
            if method == "storage.source_epoch.precheck.v2":
                return {"source_epoch_conflict": False}
            assert method == "storage.raw_object.exists.batch.v2"
            return {"objects": [{"receipt": None}]}

    from zerg.services import historical_admission

    decision = historical_admission.HistoricalAdmissionDecision(
        admitted=False,
        reason="disk_watermark",
        retry_after_seconds=60,
        disk_free_bytes=100,
        disk_free_ratio=0.01,
    )
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: Catalog())
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", _AdmissionOnlyPool)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", _AdmissionOnlyPool)
    monkeypatch.setattr(historical_admission, "evaluate_historical_admission", lambda **_kwargs: decision)
    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    payload = _payload(
        tenant_id=get_settings().archive_primary_tenant_id,
        machine_id="cinder",
        epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
    )

    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        response = await client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "repair"},
        )

    assert response.status_code == 503
    assert response.json()["detail"]["code"] == "historical_admission_paused"
    assert response.json()["detail"]["details"]["reason"] == "disk_watermark"
    assert "disk is nearly full" in response.json()["detail"]["message"]
    assert response.headers["x-longhouse-storage-admission-state"] == "disk_watermark"
    assert response.headers["x-longhouse-storage-lane"] == "repair"


@pytest.mark.asyncio
async def test_storage_v2_request_admission_does_not_reserve_optional_render_lane(monkeypatch):
    async def commit_stub(*_args, **_kwargs):
        return {"ok": True}

    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", _AdmissionOnlyPool)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", _ForbiddenRenderAdmission)
    monkeypatch.setattr(storage_router, "_commit_admitted_envelope", commit_stub)
    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        response = await client.post(
            "/agents/storage/v2/envelopes",
            content=b"{}",
            headers={"X-Longhouse-Storage-Lane": "live"},
        )
    assert response.status_code == 200
    assert response.json() == {"ok": True}


@pytest.mark.asyncio
async def test_storage_v2_releases_live_admission_before_catalog_wait(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-live-admission-") as stack:
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        headers = {"X-Longhouse-Storage-Lane": "live"}
        committed = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers=headers)
        assert committed.status_code == 200, committed.text
        receipt = committed.json()
        permit = asyncio.Semaphore(1)

        class ReplayPool:
            @asynccontextmanager
            async def admission(self, _lane):
                async with permit:
                    yield

            async def parse_envelope(self, payload, **kwargs):
                return envelope_wire.parse_envelope(payload, **kwargs)

            async def seal(self, *_args, **_kwargs):
                raise AssertionError("durable replay attempted to reseal source bytes")

        monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", ReplayPool)
        catalog_waiting = asyncio.Event()
        release_catalog = asyncio.Event()
        call = stack.catalog.call

        async def stalled_catalog_call(method, *args, **kwargs):
            if method == "storage.raw_object.exists.batch.v2" and not catalog_waiting.is_set():
                catalog_waiting.set()
                await release_catalog.wait()
            return await call(method, *args, **kwargs)

        monkeypatch.setattr(stack.catalog, "call", stalled_catalog_call)
        first = asyncio.create_task(stack.client.post("/agents/storage/v2/envelopes", json=payload, headers=headers))
        try:
            await asyncio.wait_for(catalog_waiting.wait(), timeout=2)
            second = await asyncio.wait_for(stack.client.post("/agents/storage/v2/envelopes", json=payload, headers=headers), timeout=2)
            assert second.status_code == 200, second.text
            assert second.json() == receipt
        finally:
            release_catalog.set()
            first_response = await asyncio.wait_for(first, timeout=2)
        assert first_response.status_code == 200, first_response.text
        assert first_response.json() == receipt


@pytest.mark.asyncio
async def test_storage_v2_parses_envelopes_in_a_worker_process(monkeypatch):
    parsed_in: list[int] = []
    pool_parse = RawObjectWorkerPool.parse_envelope

    async def recording_parse(self, payload, **kwargs):
        spec, parsed = await pool_parse(self, payload, **kwargs)
        parsed_in.extend(self._pool_for_lane(kwargs["lane"]).executor._processes)
        return spec, parsed

    monkeypatch.setattr(RawObjectWorkerPool, "parse_envelope", recording_parse)
    async with _storage_v2_stack(
        monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-parse-worker-", worker_processes=True
    ) as stack:
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        response = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )
        assert response.status_code == 200, response.text
        assert response.json()["envelope_id"] == payload["expected_envelope_id"]

        # Same source and epoch, so the precheck admits it and parsing must refuse it.
        broken = json.loads(json.dumps(payload))
        broken["records"] = [{"source_position": 0, "data": "\ud800"}]
        rejected = await stack.client.post(
            "/agents/storage/v2/envelopes",
            content=json.dumps(broken).encode(),
            headers={"Content-Type": "application/json", "X-Longhouse-Storage-Lane": "live"},
        )
        assert rejected.status_code == 422, rejected.text
        assert rejected.json()["detail"]["code"] == "invalid_envelope"

        # Contract errors keep their type across the process boundary, so the
        # router still maps them to 403 and 422 rather than 500.
        workers = storage_router.get_raw_object_worker_pool()
        with pytest.raises(PermissionError):
            await workers.parse_envelope(payload, tenant_id=payload["tenant_id"], machine_id="someone-else", lane="live")
        with pytest.raises(ValueError):
            await workers.parse_envelope(broken, tenant_id=payload["tenant_id"], machine_id="cinder", lane="live")

    assert parsed_in and os.getpid() not in parsed_in


@pytest.mark.asyncio
async def test_storage_v2_rejects_oversized_body_before_catalog_work(monkeypatch):
    class ForbiddenCatalog:
        async def call(self, *_args, **_kwargs):
            raise AssertionError("oversized request reached catalogd")

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: ForbiddenCatalog())
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", _AdmissionOnlyPool)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", _AdmissionOnlyPool)
    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        response = await client.post(
            "/agents/storage/v2/envelopes",
            content=b"x",
            headers={
                "Content-Length": str(storage_router.MAX_WIRE_BODY_BYTES + 1),
                "X-Longhouse-Storage-Lane": "live",
            },
        )
    assert response.status_code == 413
    assert response.json()["detail"]["code"] == "storage_envelope_too_large"


class _FailingRenderPool:
    """Render worker whose seal always fails, mirroring lane saturation."""

    def __init__(self, error: Exception) -> None:
        self.error = error
        self.seal_attempts = 0

    @asynccontextmanager
    async def admission(self, _lane):
        yield

    async def seal(self, _spec, *, lane):
        assert lane in {"live", "repair"}
        self.seal_attempts += 1
        raise self.error


@asynccontextmanager
async def _storage_v2_stack(monkeypatch, *, render_pool_factory, prefix: str, worker_processes: bool = False):
    """catalogd, the storage router and a raw worker pool in one temp root.

    The raw workers run on threads unless ``worker_processes``: spawning three
    interpreters per test cost seconds and these tests are about the route, not
    the process boundary. test_storage_v2_parses_envelopes_in_a_worker_process
    keeps the real spawn pool.
    """

    if not worker_processes:
        monkeypatch.setattr(raw_object_workers._OwnedProcessPool, "_new_executor", lambda self: ThreadPoolExecutor(self.workers))
    tempdir = TemporaryDirectory(prefix=prefix, dir="/tmp")
    root = Path(tempdir.name)
    daemon = CatalogDaemon(database_path=root / "catalog.db", socket_path=root / "catalogd.sock")
    await daemon.start()
    catalog = CatalogClient(root / "catalogd.sock")
    workers = RawObjectWorkerPool(root / "objects", live_workers=1, repair_workers=1, queue_multiplier=1)
    await workers.start()
    render_workers = render_pool_factory(root / "objects")
    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: workers)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: render_workers)

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    reset_pubsub_for_test()
    try:
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
            yield SimpleNamespace(
                client=client, catalog=catalog, raw_workers=workers, render_workers=render_workers, object_root=root / "objects"
            )
    finally:
        reset_pubsub_for_test()
        await workers.close()
        await catalog.close()
        await daemon.close()
        tempdir.cleanup()


@pytest.mark.asyncio
@pytest.mark.parametrize("materialized_before_delete", [False, True])
async def test_storage_v2_late_session_deleted_rejection_disposes_only_unreferenced_sealed_objects(monkeypatch, materialized_before_delete):
    async with _storage_v2_stack(
        monkeypatch,
        render_pool_factory=_InlineRenderPool,
        prefix="lh2-rejected-retention-",
    ) as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        first = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        if materialized_before_delete:
            committed = await stack.client.post(
                "/agents/storage/v2/envelopes",
                json=first,
                headers={"X-Longhouse-Storage-Lane": "live"},
            )
            assert committed.status_code == 200, committed.text
        accepted_paths = set(stack.object_root.rglob("*.zst"))
        assert len(accepted_paths) == (2 if materialized_before_delete else 0)

        await stack.catalog.call(
            "storage.session.delete.v2",
            {
                "session_id": first["session_id"],
                "deletion_id": str(uuid4()),
                "reason": "test",
                "deleted_at": datetime.now(UTC).isoformat(),
            },
        )
        late = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4(), data=b"late\n")
        rejected = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=late,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )

        assert rejected.status_code == 410, rejected.text
        assert rejected.json()["detail"]["code"] == "session_deleted"
        assert set(stack.object_root.rglob("*.zst")) == accepted_paths


@pytest.mark.asyncio
async def test_storage_v2_unknown_purge_kind_preserves_sealed_objects(monkeypatch):
    async with _storage_v2_stack(
        monkeypatch,
        render_pool_factory=_InlineRenderPool,
        prefix="lh2-rejected-unknown-kind-",
    ) as stack:
        stack.client.headers["X-Longhouse-Storage-Lane"] = "live"
        tenant_id = get_settings().archive_primary_tenant_id
        first = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        committed = await stack.client.post("/agents/storage/v2/envelopes", json=first)
        assert committed.status_code == 200, committed.text
        await stack.catalog.call(
            "storage.session.delete.v2",
            {
                "session_id": first["session_id"],
                "deletion_id": str(uuid4()),
                "reason": "test",
                "deleted_at": datetime.now(UTC).isoformat(),
            },
        )
        catalog_call = stack.catalog.call
        before_purge = None

        def stored_bytes():
            return {path: path.read_bytes() for path in stack.object_root.rglob("*.zst")}

        async def unknown_purge_kind(method, *args, **kwargs):
            nonlocal before_purge
            page = await catalog_call(method, *args, **kwargs)
            if method == "storage.session.purge_manifest.v2":
                before_purge = stored_bytes()
                page["objects"].append({"kind": "unknown", "key": "unrecognized-reference"})
            return page

        monkeypatch.setattr(stack.catalog, "call", unknown_purge_kind)
        late = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4(), data=b"late\n")
        rejected = await stack.client.post("/agents/storage/v2/envelopes", json=late)

        assert rejected.status_code == 410, rejected.text
        assert stored_bytes() == before_purge


@pytest.mark.asyncio
async def test_storage_v2_ambiguous_catalog_commit_preserves_sealed_objects(monkeypatch):
    async with _storage_v2_stack(
        monkeypatch,
        render_pool_factory=_InlineRenderPool,
        prefix="lh2-rejected-ambiguous-",
    ) as stack:
        payload = _payload(
            tenant_id=get_settings().archive_primary_tenant_id,
            machine_id="cinder",
            epoch=uuid4(),
        )
        catalog_call = stack.catalog.call

        async def ambiguous_commit(method, *args, **kwargs):
            if method == "storage.raw_object.commit.v2":
                raise CatalogUnavailable("catalog commit outcome is unknown", outcome_unknown=True)
            return await catalog_call(method, *args, **kwargs)

        monkeypatch.setattr(stack.catalog, "call", ambiguous_commit)
        response = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )

        assert response.status_code == 503, response.text
        assert response.json()["detail"]["code"] == "catalog_unavailable"
        assert len(set(stack.object_root.rglob("*.zst"))) == 2


@pytest.mark.asyncio
async def test_storage_v2_render_seal_failure_rejects_the_envelope_instead_of_committing_it(monkeypatch):
    """A render that will not seal must fail the commit, not become silent debt.

    Committing raw-only handed the engine a durable receipt and advanced its
    cursor, while the events reached no timeline, detail, search or embedding
    read. Renders are per-batch deltas, so nothing backfilled them and a
    re-send short-circuited on dedup.
    """

    pool = _FailingRenderPool(storage_router.RenderObjectWorkerBusy("render lane full"))
    async with _storage_v2_stack(
        monkeypatch,
        render_pool_factory=lambda _root: pool,
        prefix="lh2-render-seal-failure-",
    ) as stack:
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        bus = get_pubsub()

        response = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )

        assert pool.seal_attempts == 1
        assert response.status_code == 503, response.text
        assert response.json()["detail"]["code"] == "storage_lane_busy"

        existing = await stack.catalog.call(
            "storage.raw_object.exists.batch.v2",
            {"envelope_ids": [payload["expected_envelope_id"]]},
        )
        assert existing["objects"][0]["exists"] is False
        assert existing["objects"][0]["receipt"] is None

        with bus.subscribe(topic_session(payload["session_id"]), since_seq=0) as session_sub:
            assert await session_sub.next_message(timeout=0.05) is None


@pytest.mark.asyncio
async def test_storage_v2_envelope_without_message_rows_still_wakes_clients(monkeypatch):
    """Fanout follows served state, not message counters.

    An envelope of only system rows changes what the timeline and detail pages
    serve while leaving user/assistant/tool counts at zero. Gating the fanout
    on those counters left the change invisible until an unrelated commit
    happened to wake the page.
    """

    async with _storage_v2_stack(
        monkeypatch,
        render_pool_factory=_InlineRenderPool,
        prefix="lh2-system-only-fanout-",
    ) as stack:
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        for record in payload["render"]["records"]:
            record["role"] = "system"
        bus = get_pubsub()

        response = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )

        assert response.status_code == 200, response.text
        assert response.json()["render_state"] == "ready"

        session = await stack.catalog.call("storage.session.read.v2", {"session_id": payload["session_id"]})
        assert session["session"]["user_messages"] == 0
        assert session["session"]["assistant_messages"] == 0
        assert session["session"]["tool_calls"] == 0

        with (
            bus.subscribe(topic_session(payload["session_id"]), since_seq=0) as session_sub,
            bus.subscribe(TOPIC_TIMELINE, since_seq=0) as timeline_sub,
        ):
            session_msg = await session_sub.next_message(timeout=0.1)
            timeline_msg = await timeline_sub.next_message(timeout=0.1)
        assert session_msg is not None
        assert timeline_msg is not None
        # Only the session's own wake names its commit (zerg.services.wake_rows).
        session_payload = {
            key: value
            for key, value in session_msg.payload.items()
            if key not in {"transcript_revision", "catalog_commit_seq", "rows_skipped"}
        }
        assert session_payload == timeline_msg.payload
        assert type(session_msg.payload["transcript_revision"]) is int
        assert session_msg.payload["events_inserted"] == 2

        replay = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )
        assert replay.status_code == 200
        with bus.subscribe(topic_session(payload["session_id"]), since_seq=0) as replay_sub:
            assert await replay_sub.next_message(timeout=0.05) is not None
            assert await replay_sub.next_message(timeout=0.05) is None


@pytest.mark.asyncio
async def test_storage_v2_render_page_drops_one_unreadable_event_instead_of_the_page(monkeypatch):
    """A single poisoned row must not 503 the whole detail page.

    Objects sealed before `order_time_us` was bounded to the representable
    datetime range can still hold a row the read path cannot express. A
    parser-revision re-mint repairs them from durable raw; until then the page
    serves the rows it can read.
    """

    session_id = uuid4()
    generation_id = uuid4()
    source_epoch = uuid4()
    object_hash = "a" * 64
    source_envelope_id = "b" * 64

    spec = RenderObjectSpec(
        session_id=session_id,
        render_generation=generation_id,
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="codex",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        source_envelope_id=source_envelope_id,
        records=(
            RenderRecord(
                event_id="poisoned",
                order_time_us=MAX_ORDER_TIME_US + 1,
                source_position=0,
                event_subordinal=0,
                role="user",
                content_text="unreadable",
            ),
            RenderRecord(
                event_id="readable",
                order_time_us=1_720_780_400_000_000,
                source_position=1,
                event_subordinal=0,
                role="user",
                content_text="hello",
            ),
        ),
    )

    class _Catalog:
        async def call(self, method, _params, *, timeout_seconds=None):
            assert method == "storage.session.render_manifest.v2"
            return {
                "found": True,
                "current_generation_id": str(generation_id),
                "generation": {"generation_id": str(generation_id), "event_count": 2},
                "abandoned_events": 0,
                "objects": [
                    {
                        "object_path": "render.zst",
                        "object_hash": object_hash,
                        "source_envelope_id": source_envelope_id,
                    }
                ],
            }

    class _RenderPool:
        async def read_many(self, items, **kwargs):
            return [await self.read(object_path, object_hash, **kwargs) for object_path, object_hash in items]

        async def read(self, *_args, **_kwargs):
            return SimpleNamespace(spec=spec, object_hash=object_hash, payload_hash=object_hash)

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: _Catalog())
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: _RenderPool())

    def _no_raw():
        raise AssertionError("a session detail read must never open raw")

    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", _no_raw)

    page = await storage_router.read_storage_v2_session_events_page(
        session_id=session_id,
        owner_id="1",
        cursor=None,
        anchor="start",
        limit=20,
    )

    assert [event["event_id"] for event in page["events"]] == ["readable"]


@pytest.mark.asyncio
async def test_storage_v2_unrepresentable_order_time_is_rejected_as_an_invalid_envelope(monkeypatch):
    """A render row the read path cannot express is a contract violation.

    The engine quarantines a 422 into health where `longhouse shipping discard`
    clears it; a 503 would make it retry the same invalid bytes forever.
    """

    async with _storage_v2_stack(
        monkeypatch,
        render_pool_factory=_InlineRenderPool,
        prefix="lh2-order-time-bound-",
    ) as stack:
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        payload["render"]["records"][0]["order_time_us"] = MAX_ORDER_TIME_US + 1
        payload["render"]["records"][1]["order_time_us"] = MAX_ORDER_TIME_US + 2

        response = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )

        assert response.status_code == 422, response.text
        assert response.json()["detail"]["code"] == "invalid_envelope"
        assert "representable timestamp range" in response.json()["detail"]["message"]

        existing = await stack.catalog.call(
            "storage.raw_object.exists.batch.v2",
            {"envelope_ids": [payload["expected_envelope_id"]]},
        )
        assert existing["objects"][0]["exists"] is False


@pytest.mark.asyncio
async def test_storage_v2_commit_links_delivered_send_receipt_to_its_user_event(monkeypatch):
    """A Longhouse send resolves by identity once its echo is ingested.

    The provider writes the injected text into its own transcript with no
    Longhouse identity, so the commit path links the delivered receipt to the
    user event it became, and the workspace projects that link so clients
    never guess by text and time.
    """
    from zerg.services import session_input_links

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-input-link-") as stack:
        tenant_id = get_settings().archive_primary_tenant_id
        session_id = uuid4()
        payload = _payload(tenant_id=tenant_id, machine_id="cinder", epoch=uuid4())
        payload["session_id"] = str(session_id)
        now_us = int(datetime.now(UTC).timestamp() * 1_000_000)
        for offset, record in enumerate(payload["render"]["records"]):
            record["order_time_us"] = now_us + offset
        await stack.catalog.call(
            "session.input.receipt.upsert.v2",
            {
                "receipt": {
                    "owner_id": 1,
                    "session_id": str(session_id),
                    "provider": "codex",
                    "text": "hello",
                    "intent": "auto",
                    "status": "delivered",
                    "client_request_id": "ios-req-1",
                    "delivery_request_id": None,
                    "device_id": "cinder",
                    "thread_id": None,
                    "control_command_id": None,
                    "archive_session_input_id": None,
                    "enqueue_archive_projection": False,
                    "error": None,
                    "expires_at": None,
                }
            },
        )

        response = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )
        assert response.status_code == 200, response.text

        listed = await stack.catalog.call("session.input.receipts.list.v2", {"session_id": str(session_id)})
        assert [(receipt["client_request_id"], receipt["durable_event_id"]) for receipt in listed["receipts"]] == [("ios-req-1", "user-1")]

        projected = await session_input_links.session_input_receipts(stack.catalog, session_id)
        assert [(receipt["client_request_id"], receipt["event_id"]) for receipt in projected] == [("ios-req-1", "user-1")]


@pytest.mark.parametrize(
    "data",
    [
        b'{"type":"user","message":{"content":"plain"}}\n',
        '{"t":"caf\u00e9 \u4e2d \U0001f600 \\u0000 \\" tab\t"}\n'.encode(),
        b"\x00\x1f control bytes and a lone \\ud800 spelled as text\n",
    ],
)
def test_text_records_parse_to_the_same_bytes_and_envelope_as_base64(data):
    payload = _payload(tenant_id="tenant", machine_id="machine", epoch=UUID(int=1), data=data)
    text_payload = json.loads(json.dumps(payload))
    text_payload["records"] = [{"source_position": 0, "data": data.decode("utf-8")}]
    # The engine serializes the string; the host sees whatever JSON escaping it chose.
    text_payload = json.loads(json.dumps(text_payload, ensure_ascii=False))

    base_spec, base_meta = envelope_wire.parse_envelope(payload, tenant_id="tenant", machine_id="machine", lane="repair")
    text_spec, text_meta = envelope_wire.parse_envelope(text_payload, tenant_id="tenant", machine_id="machine", lane="repair")

    assert text_spec.records == base_spec.records
    assert text_spec.records[0].data == data
    assert text_meta["expected_envelope_id"] == base_meta["expected_envelope_id"]


@pytest.mark.parametrize(
    ("record", "message"),
    [
        ({"source_position": 0, "data": "\ud800"}, "not valid UTF-8"),
        ({"source_position": 0, "data": 5}, "must be a string"),
        ({"source_position": 0, "data": "x", "data_b64": "eA=="}, "one of data or data_b64"),
        ({"source_position": 0}, "one of data or data_b64"),
    ],
)
def test_text_records_refuse_what_cannot_be_source_bytes(record, message):
    payload = _payload(tenant_id="tenant", machine_id="machine", epoch=UUID(int=1))
    payload["records"] = [record]

    with pytest.raises(ValueError, match=message):
        envelope_wire.parse_envelope(payload, tenant_id="tenant", machine_id="machine", lane="repair")


def test_json_string_raw_record_cannot_acquire_native_provider_authority():
    native = {
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "<codex_internal_context>native</codex_internal_context>"}],
        }
    }
    data = json.dumps(json.dumps(native)).encode()
    payload = _payload(tenant_id="tenant", machine_id="machine", epoch=UUID(int=1), data=data)
    raw_spec, metadata = envelope_wire.parse_envelope(payload, tenant_id="tenant", machine_id="machine", lane="repair")

    assert raw_spec.records[0].data == data
    assert metadata["render_spec"].records[0].interaction_kind == "durable_user_message"


@pytest.mark.asyncio
@pytest.mark.parametrize("encoding", ["zstd", "identity"])
@pytest.mark.parametrize("record_encoding", ["utf8", "base64"])
async def test_storage_v2_envelope_commits_in_each_advertised_encoding(monkeypatch, encoding, record_encoding):
    import zstandard

    async with _storage_v2_stack(
        monkeypatch,
        render_pool_factory=_InlineRenderPool,
        prefix="lh2-encoding-",
    ) as stack:
        capabilities = await stack.client.get("/agents/storage/v2/capabilities")
        assert capabilities.json()["envelope_content_encodings"] == ["zstd", "identity"]
        assert capabilities.json()["envelope_record_encodings"] == ["utf8", "base64"]

        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        if record_encoding == "utf8":
            # The engine's wire form: records as text inside a zstd body.
            payload["records"] = [
                {"source_position": record["source_position"], "data": base64.b64decode(record["data_b64"]).decode()}
                for record in payload["records"]
            ]
        body = json.dumps(payload).encode()
        if encoding == "zstd":
            body = zstandard.ZstdCompressor(level=3).compress(body)
        response = await stack.client.post(
            "/agents/storage/v2/envelopes",
            content=body,
            headers={
                "Content-Type": "application/json",
                "Content-Encoding": encoding,
                "X-Longhouse-Storage-Lane": "live",
            },
        )
        assert response.status_code == 200, response.text
        assert response.json()["envelope_id"] == payload["expected_envelope_id"]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("case", "status_code", "code"),
    [
        ("expands_past_cap", 413, "storage_envelope_too_large"),
        ("not_zstd", 400, "invalid_content_encoding"),
        ("trailing_garbage", 400, "invalid_content_encoding"),
        ("unknown_encoding", 415, "unsupported_content_encoding"),
    ],
)
async def test_storage_v2_rejects_bad_encoded_bodies_before_catalog_work(monkeypatch, case, status_code, code):
    import zstandard

    class ForbiddenCatalog:
        async def call(self, *_args, **_kwargs):
            raise AssertionError("rejected body reached catalogd")

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: ForbiddenCatalog())
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", _AdmissionOnlyPool)
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", _AdmissionOnlyPool)
    # A small cap keeps the expansion case cheap; the decoder must refuse
    # output past it no matter how small the compressed body is.
    monkeypatch.setattr(storage_router, "MAX_WIRE_BODY_BYTES", 64 * 1024)
    encoding = "zstd"
    if case == "expands_past_cap":
        body = zstandard.ZstdCompressor(level=1).compress(b"{" + b" " * (1024 * 1024) + b"}")
        assert len(body) < 64 * 1024
    elif case == "not_zstd":
        body = b'{"not": "compressed"}'
    elif case == "trailing_garbage":
        body = zstandard.ZstdCompressor(level=1).compress(b"{}") + b"garbage"
    else:
        body = b"{}"
        encoding = "br"

    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        response = await client.post(
            "/agents/storage/v2/envelopes",
            content=body,
            headers={"Content-Encoding": encoding, "X-Longhouse-Storage-Lane": "live"},
        )
    assert response.status_code == status_code, response.text
    assert response.json()["detail"]["code"] == code


@pytest.mark.asyncio
@pytest.mark.parametrize(("limit", "expected_calls"), [(1, 1), (100, 2)])
async def test_storage_v2_render_reader_pages_the_manifest_only_as_far_as_it_reads(monkeypatch, limit, expected_calls):
    """A short tail read costs one small manifest page; a long one continues exactly where it stopped."""

    session_id, generation_id, source_epoch = uuid4(), uuid4(), uuid4()
    base_us = 1_720_780_400_000_000
    specs, manifests = {}, []
    for index in range(40):
        object_hash = f"{index:064x}"
        specs[object_hash] = RenderObjectSpec(
            session_id=session_id,
            render_generation=generation_id,
            parser_revision="engine-parser-v2",
            ordering_revision="semantic-order-v2",
            machine_id="cinder",
            provider="codex",
            opaque_source_id="history.jsonl",
            source_epoch=source_epoch,
            source_envelope_id=object_hash,
            records=(
                RenderRecord(
                    event_id=f"event-{index}",
                    order_time_us=base_us + index,
                    source_position=index,
                    event_subordinal=0,
                    role="user",
                    content_text=f"message {index}",
                ),
            ),
        )
        order_key = json.dumps([base_us + index, "cinder", "codex", "history.jsonl", str(source_epoch), index, 0])
        manifests.append(
            {
                "object_id": f"object-{index:02d}",
                "object_path": object_hash,
                "object_hash": object_hash,
                "source_envelope_id": object_hash,
                "first_order_key": order_key,
                "last_order_key": order_key,
            }
        )
    calls = []

    class _Catalog:
        async def call(self, method, params, *, timeout_seconds=None):
            assert method == "storage.session.render_manifest.v2"
            calls.append(params)
            newest_first = list(reversed(manifests))
            cursor = params.get("object_cursor")
            if cursor is not None:
                last_object_id = json.loads(cursor)[-1]
                newest_first = newest_first[[item["object_id"] for item in newest_first].index(last_object_id) + 1 :]
            return {
                "found": True,
                "current_generation_id": str(generation_id),
                "generation": {"generation_id": str(generation_id), "event_count": 40},
                "abandoned_events": 0,
                "objects": newest_first[: params["limit"]],
                "objects_truncated": len(newest_first) > params["limit"],
            }

    class _RenderPool:
        async def read_many(self, items, **kwargs):
            return [await self.read(object_path, object_hash, **kwargs) for object_path, object_hash in items]

        async def read(self, object_path, *_args, **_kwargs):
            return SimpleNamespace(spec=specs[object_path], object_hash=object_path, payload_hash=object_path)

    monkeypatch.setattr(storage_router, "get_catalogd_client", lambda: _Catalog())
    monkeypatch.setattr(storage_router, "get_render_object_worker_pool", lambda: _RenderPool())
    monkeypatch.setattr(storage_router, "get_raw_object_worker_pool", lambda: SimpleNamespace())

    page = await storage_router.read_storage_v2_session_events_page(
        session_id=session_id,
        owner_id="1",
        cursor=None,
        anchor="tail",
        limit=limit,
    )

    assert [event["event_id"] for event in page["events"]] == [f"event-{index}" for index in range(40 - min(limit, 40), 40)]
    assert page["has_more"] is (limit < 40)
    assert len(calls) == expected_calls
    assert calls[0]["limit"] == 32 and "object_cursor" not in calls[0]
    if expected_calls == 2:
        assert json.loads(calls[1]["object_cursor"])[-1] == "object-08"


@pytest.mark.asyncio
async def test_storage_v2_ingest_counts_unrecognized_transcript_shapes(monkeypatch):
    from zerg.services.shape_canary import canary

    canary.__init__()
    unknown = b'{"type":"zz-future-event","secret":"never stored","version":"9.9.9"}\n'
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-shape-canary-") as stack:
        payload = _payload(
            tenant_id=get_settings().archive_primary_tenant_id,
            machine_id="cinder",
            epoch=uuid4(),
            data=unknown,
            provider="claude",
        )
        response = await stack.client.post(
            "/agents/storage/v2/envelopes",
            json=payload,
            headers={"X-Longhouse-Storage-Lane": "live"},
        )
        assert response.status_code == 200, response.text

    rows = canary.snapshot()
    assert [(r["provider"], r["cli_version"], r["shape"], r["count"]) for r in rows] == [("claude", "9.9.9", "zz-future-event", 1)]
    assert "never stored" not in repr(rows)


def test_shape_canary_ignores_classified_shapes_and_flags_garbage():
    from zerg.services.shape_canary import observe_records
    from zerg.storage_v2.raw_objects import RawRecord

    lines = [
        b'{"type":"ai-title","aiTitle":"t","sessionId":"s","version":"2.1.325"}',
        b"not json",
    ]
    seen = observe_records("claude", "byte_offset", [RawRecord(i, line) for i, line in enumerate(lines)])
    assert seen == {"version": "2.1.325", "unclassified": {"<unparseable>": 1}}
    assert observe_records("cursor", "byte_offset", []) is None


def test_transcript_census_loads_from_the_runtime_image_path(monkeypatch):
    # The runtime image copies the census alone to /schemas/, one level below /,
    # and does not ship zerg.qa.
    monkeypatch.setitem(sys.modules, "zerg.qa", None)
    monkeypatch.setitem(sys.modules, "zerg.qa.provider_sqlite", None)
    source = Path(__file__).resolve().parents[2] / "scripts" / "qa" / "transcript_census.py"
    namespace = {"__file__": "/schemas/transcript_census.py", "__name__": "_census_at_image_path"}
    exec(compile(source.read_text(encoding="utf-8"), str(source), "exec"), namespace)
    assert callable(namespace["SHAPERS"]["claude"])


def test_shape_canary_turns_off_instead_of_failing_when_the_census_cannot_load(tmp_path, monkeypatch):
    import zerg.services.shape_canary as shape_canary

    broken = tmp_path / "transcript_census.py"
    broken.write_text("raise IndexError(2)\n", encoding="utf-8")
    monkeypatch.setattr(shape_canary, "_CENSUS_CANDIDATES", (broken,))
    shape_canary._census.cache_clear()
    try:
        assert shape_canary.available() is False
        assert shape_canary.observe_records("claude", "byte_offset", []) is None
    finally:
        shape_canary._census.cache_clear()


@pytest.mark.asyncio
async def test_storage_v2_media_refuses_types_that_are_not_raster_images(monkeypatch):
    """SVG can carry script, and media is served from the app's own origin."""

    def _no_catalog():
        raise AssertionError("a refused type must not reach the catalog")

    monkeypatch.setattr(storage_router, "get_catalogd_client", _no_catalog)
    app = FastAPI()
    app.include_router(storage_router.router)
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(device_id="cinder", owner_id=1)
    app.dependency_overrides[require_single_tenant] = lambda: None
    svg = b'<svg xmlns="http://www.w3.org/2000/svg"><script>1</script></svg>'
    svg_hash = hashlib.sha256(svg).hexdigest()
    png_hash = hashlib.sha256(b"png").hexdigest()

    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://test") as client:
        claim = await client.post(
            "/agents/storage/v2/media/claims",
            json={
                "items": [
                    {"sha256": svg_hash, "mime_type": "image/svg+xml", "byte_size": len(svg)},
                    {"sha256": png_hash, "mime_type": "image/png", "byte_size": 3},
                ]
            },
        )
        assert claim.status_code == 200, claim.text
        assert claim.json() == {
            "needed": [],
            "present": [],
            "rejected": [{"sha256": svg_hash, "reason": "unsupported_mime_type"}],
        }

        for declared in ("image/svg+xml", "IMAGE/SVG+XML; charset=utf-8", "text/html", "image/bmp"):
            upload = await client.put(
                f"/agents/storage/v2/media/{svg_hash}",
                content=svg,
                headers={"Content-Type": declared, "X-Longhouse-Storage-Lane": "live"},
            )
            assert upload.status_code == 415, (declared, upload.text)
            assert upload.json()["detail"]["code"] == "unsupported_media_type"


@pytest.mark.parametrize(
    ("stored", "served", "disposition"),
    [
        ("image/png", "image/png", None),
        ("image/JPEG; q=1", "image/jpeg", None),
        ("image/webp", "image/webp", None),
        ("image/gif", "image/gif", None),
        ("image/svg+xml", "application/octet-stream", "attachment"),
        ("text/html", "application/octet-stream", "attachment"),
        (None, "application/octet-stream", "attachment"),
    ],
)
def test_media_blob_response_is_inert_for_every_stored_type(stored, served, disposition):
    response = storage_router.media_blob_response("a" * 64, stored, 4, b"data")
    assert response.media_type == served
    assert response.headers["content-type"] == served
    assert response.headers["x-content-type-options"] == "nosniff"
    assert response.headers["content-security-policy"] == ("default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; sandbox")
    assert response.headers.get("content-disposition") == disposition
    assert response.headers["content-length"] == "4"
    assert response.headers["cache-control"] == "private, max-age=31536000, immutable"


def test_stored_byte_ceiling_message_names_usage_and_limit():
    from zerg.routers.agents_storage_v2 import _storage_pause_message
    from zerg.services.historical_admission import HistoricalAdmissionDecision

    message = _storage_pause_message(
        HistoricalAdmissionDecision(
            False,
            "stored_byte_ceiling",
            300,
            stored_bytes=5 * 1024**3,
            stored_ceiling_bytes=5 * 1024**3,
        )
    )

    assert "5.0 GiB of 5.0 GiB" in message
    assert "existing sessions stay readable" in message


@pytest.mark.asyncio
async def test_storage_v2_dense_user_history_commits_and_replays(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-dense-") as stack:
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())
        template = payload["render"]["records"][0]
        payload["render"]["records"] = [dict(template, event_id=f"user-{i}", event_subordinal=i) for i in range(257)]
        receipts = []
        for _ in range(2):
            response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "repair"})
            assert response.status_code == 200, response.text
            receipts.append(response.json())
        assert receipts[0]["commit_seq"] == receipts[1]["commit_seq"]
