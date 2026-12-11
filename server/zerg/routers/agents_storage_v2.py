"""Storage-v2 durability boundary for Machine Agent source envelopes."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import logging
import os
from collections import OrderedDict
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from time import monotonic
from types import SimpleNamespace
from typing import Any
from typing import Literal
from uuid import UUID
from weakref import WeakValueDictionary

import zstandard
from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import Query
from fastapi import Request
from fastapi import Response
from fastapi import status
from pydantic import BaseModel
from pydantic import ConfigDict
from pydantic import Field

from zerg.auth.caller import caller_principal
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.catalogd.store import SOURCE_RESUME_MAX_SOURCES
from zerg.catalogd.store import storage_projectors_for_provider
from zerg.config import get_settings
from zerg.dependencies.agents_auth import owner_id_from_caller
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.agents_auth import verify_agents_caller
from zerg.middleware.request_metrics import RECEIVED_AT_SCOPE_KEY
from zerg.models.device_token import DeviceToken
from zerg.provider_contract.provider_interaction_semantics import INTERACTION_COMPACTION_BOUNDARY
from zerg.provider_contract.provider_interaction_semantics import INTERACTION_PROVIDER_NOTIFICATION
from zerg.provider_contract.provider_interaction_semantics import provider_notification_display_text
from zerg.provider_contract.provider_interaction_semantics import semantic_event_included
from zerg.routers.backpressure import catalog_backpressure_headers
from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.media_store import allowed_media_mime_type
from zerg.services.raw_object_workers import RawObjectWorkerBusy
from zerg.services.raw_object_workers import RawObjectWorkerError
from zerg.services.raw_object_workers import RawObjectWorkerPool
from zerg.services.raw_object_workers import get_raw_object_worker_pool
from zerg.services.raw_object_workers import storage_v2_root
from zerg.services.render_object_workers import RenderObjectWorkerBusy
from zerg.services.render_object_workers import RenderObjectWorkerError
from zerg.services.render_object_workers import RenderObjectWorkerPool
from zerg.services.render_object_workers import get_render_object_worker_pool
from zerg.services.session_input_links import user_input_candidates
from zerg.services.shape_canary import canary as shape_canary
from zerg.services.storage_v2_semantics import StorageV2SemanticRecoveryError
from zerg.services.storage_v2_semantics import StorageV2SemanticRecoveryPermanentError
from zerg.services.storage_v2_semantics import enrich_render_interaction_kinds
from zerg.services.transcript_materializer import CURRENT_TURN
from zerg.services.transcript_materializer import enqueue_transcripts
from zerg.services.transcript_materializer import ingest_from_place
from zerg.speed.transcript_latency import SERVER_MS_HEADER
from zerg.speed.transcript_latency import SHIP_TRACE_HEADER
from zerg.speed.transcript_latency import ShipTrace
from zerg.speed.transcript_latency import newest_row_ms
from zerg.speed.transcript_latency import observe_ingest
from zerg.speed.transcript_latency import parse_ship_trace
from zerg.storage_v2.branching import infers_branches_from_parent_links
from zerg.storage_v2.branching import superseded_user_event_ids
from zerg.storage_v2.contracts import DurableReceipt
from zerg.storage_v2.contracts import RawExportCursor
from zerg.storage_v2.contracts import RenderDetailCursor
from zerg.storage_v2.contracts import decode_raw_export_cursor_token
from zerg.storage_v2.contracts import decode_render_detail_cursor_token
from zerg.storage_v2.contracts import raw_export_cursor_token
from zerg.storage_v2.contracts import render_detail_cursor_token
from zerg.storage_v2.contracts import render_event_tag
from zerg.storage_v2.cutover import STORAGE_V2_CUTOVER
from zerg.storage_v2.envelope_wire import canonical_uuid
from zerg.storage_v2.envelope_wire import lower_hash
from zerg.storage_v2.fields import canonical_text
from zerg.storage_v2.media_objects import MAX_MEDIA_BYTES
from zerg.storage_v2.media_objects import MediaObjectCorruptError
from zerg.storage_v2.media_objects import MediaObjectSpec
from zerg.storage_v2.media_objects import MediaObjectValidationError
from zerg.storage_v2.media_objects import media_object_relative_path
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.object_store import ObjectStoreError
from zerg.storage_v2.raw_objects import MAX_RECORD_BYTES
from zerg.storage_v2.raw_objects import MAX_RECORDS
from zerg.storage_v2.raw_objects import RawObjectCorruptError
from zerg.storage_v2.raw_objects import RawObjectValidationError
from zerg.storage_v2.render_objects import RenderObjectCorruptError
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderObjectValidationError
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.render_objects import decode_render_object
from zerg.storage_v2.render_objects import encode_render_object
from zerg.storage_v2.row_identity import ReadCopies
from zerg.storage_v2.row_identity import Source
from zerg.storage_v2.row_identity import name_repeats
from zerg.storage_v2.row_identity import primary_source
from zerg.storage_v2.row_identity import served_row_id
from zerg.storage_v2.tool_starts import superseded_tool_start_ids
from zerg.utils import fast_json
from zerg.utils.server_timing import ServerTimingRecorder

_SESSION_DETAIL_CATALOG_TIMEOUT_SECONDS = 4.25
# A timeline page fetches many images at once, so this is an interactive read
# with its own bound rather than the catalog's one-second default.
_MEDIA_MANIFEST_CATALOG_TIMEOUT_SECONDS = 4.25
_STORAGE_COMMIT_CATALOG_TIMEOUT_SECONDS = 10.0
_SESSION_DETAIL_WORKER_QUEUE_TIMEOUT_SECONDS = 4.25
# A background read (the transcript materializer) waits behind repair work on
# the background lane rather than failing fast as a page a person waits on
# does (``zerg.services.render_shadow.READ_QUEUE_SECONDS``).
_BACKGROUND_READ_QUEUE_TIMEOUT_SECONDS = 30.0
_BACKGROUND_READ_OPERATION_TIMEOUT_SECONDS = 30.0
READ_LANES = frozenset({"user", "background"})

router = APIRouter(prefix="/agents/storage/v2", tags=["agents"])
logger = logging.getLogger(__name__)

MAX_WIRE_BODY_BYTES = 48 * 1024 * 1024
# Envelope bodies the Machine Agent may send. It persists every envelope as
# zstd and used to decompress it just to send it; shipping the stored bytes
# cuts wire volume several-fold on the uplinks that bound history import.
ENVELOPE_CONTENT_ENCODINGS = ("zstd", "identity")
# The engine's level-1 streaming encoder uses windows of a few MiB. The cap
# bounds decoder memory for any frame a client can send.
_ZSTD_MAX_WINDOW_BYTES = 32 * 1024 * 1024
_ZSTD_READ_CHUNK_BYTES = 1024 * 1024
ENVELOPE_RECORD_ENCODINGS = ("utf8", "base64")
_RENDER_MANIFEST_LIMIT = 1_000
# Most reads stop within a handful of objects (live 48h: p50 2, p99 47), so
# the manifest is fetched in growing pages up to the same total bound instead
# of shipping all 1000 descriptors on every open.
_RENDER_MANIFEST_FIRST_PAGE = 32
_RENDER_MANIFEST_GROWTH = 4
# Objects are consumed two at a time: the page's stop rule and Claude's branch
# inference are evaluated at that granularity, so it is part of the response.
_RENDER_READ_BATCH = 2
# Reading is decoupled from consuming. Each worker round trip costs about as
# much as decoding a small object, and a live session's objects are small (the
# dogfood session behind the external poller: 10.8k objects, 1.7 KB each, about
# 140 per 200-event page). Reads therefore go ahead in growing batches (2, 4,
# ..., 32 objects), so a page that stops after two objects reads at most four,
# and a long page pays one round trip per 32. Unconsumed read-ahead is dropped,
# so memory is bounded by the batch: at most 32 objects and about 4 MiB of
# payload beyond what the page itself needs.
_RENDER_READ_AHEAD_MAX_OBJECTS = 32
_RENDER_READ_AHEAD_MAX_BYTES = 4 * 1024 * 1024
_MAX_MEDIA_CLAIMS = 512
_SESSION_DETAIL_READ_LOCKS: WeakValueDictionary[str, asyncio.Lock] = WeakValueDictionary()
# Refusals that mean "the writer is busy", not "your request is wrong". Those
# carry a Retry-After so the Machine Agent paces the lane instead of retrying
# into the same queue.
_BACKPRESSURE_ERROR_CODES = frozenset({"catalog_unavailable", "storage_lane_busy"})


def _http_error(
    status_code: int,
    code: str,
    message: str,
    *,
    details: dict[str, Any] | None = None,
    headers: dict[str, str] | None = None,
) -> HTTPException:
    if headers is None and status_code == status.HTTP_503_SERVICE_UNAVAILABLE and code in _BACKPRESSURE_ERROR_CODES:
        headers = catalog_backpressure_headers()
    return HTTPException(
        status_code=status_code,
        detail={"code": code, "message": message, "details": details or {}},
        headers=headers,
    )


def _storage_pause_message(decision) -> str:
    """What a person reads when an upload is refused; the reason code stays in details."""
    if decision.reason == "stored_byte_ceiling":
        used = _gib(decision.stored_bytes)
        limit = _gib(decision.stored_ceiling_bytes)
        return (
            f"This workspace is at its storage limit ({used} of {limit}). "
            "New session history is paused and existing sessions stay readable. "
            "Ask the operator to raise the limit, or move to a machine you own."
        )
    if decision.reason == "import_budget_reached":
        used = _gib(decision.stored_bytes)
        limit = _gib(decision.stored_ceiling_bytes)
        return (
            f"This workspace has imported {used} of older history, its limit of {limit}. "
            "Sessions you start now keep syncing; the rest of your older history stays on your machine."
        )
    if decision.reason in {"disk_watermark", "disk_sample_unavailable"}:
        return "The hosting disk is nearly full, so new session history is paused. Existing sessions stay readable."
    return "Historical storage work is paused; live traffic remains reserved."


def _gib(value) -> str:
    if value is None:
        return "unknown"
    # A small budget (an operator override) reads as MiB, not "0.0 GiB".
    return f"{value / 1024**3:.1f} GiB" if value >= 1024**3 else f"{value / 1024**2:.0f} MiB"


def _raise_historical_storage_backpressure(decision, *, path: str, lane: str) -> None:
    from zerg.metrics import historical_admission_rejections_total

    historical_admission_rejections_total.labels(path=path, reason=decision.reason).inc()
    headers = {
        "Retry-After": str(decision.retry_after_seconds),
        "X-Longhouse-Storage-Lane": lane,
        "X-Longhouse-Storage-Backpressure": "historical_admission",
        "X-Longhouse-Storage-Admission-State": decision.reason,
    }
    raise _http_error(
        status.HTTP_503_SERVICE_UNAVAILABLE,
        "historical_admission_paused",
        _storage_pause_message(decision),
        details={
            "reason": decision.reason,
            "disk_free_bytes": decision.disk_free_bytes,
            "disk_free_ratio": decision.disk_free_ratio,
            "stored_bytes": decision.stored_bytes,
            "stored_ceiling_bytes": decision.stored_ceiling_bytes,
        },
        headers=headers,
    )


def _is_history_import(request: Request, lane: str) -> bool:
    """The Machine Agent marks backlog uploads of old sources; live work never is."""
    from zerg.services.historical_admission import IMPORT_HEADER
    from zerg.services.historical_admission import IMPORT_HEADER_VALUE

    return lane == "repair" and request.headers.get(IMPORT_HEADER, "").strip().lower() == IMPORT_HEADER_VALUE


async def _admit_historical_storage(*, admitted_bytes: int, path: str, lane: str, import_history: bool = False) -> None:
    await admit_storage_write(admitted_bytes=admitted_bytes, path=path, lane=lane, import_history=import_history)


async def admit_storage_write(
    *,
    admitted_bytes: int,
    path: str,
    lane: str = "live",
    import_history: bool = False,
    enforce_stored_ceiling: bool = True,
    small_write: bool = False,
) -> None:
    """Refuse a write that would grow the tenant's disk past its limits (503 + Retry-After).

    Every route that can store meaningful bytes calls this before it writes:
    transcript envelopes and media, native-state snapshots, input attachments,
    bug reports, and (disk watermark only) data exports. ``lane="repair"``
    also spends the historical byte budget.

    ``small_write`` is a person's own few-MB write (a message's images, a bug
    report): it may go ``small_write_headroom_bytes`` past the ceiling, and when
    even that is spent it is refused with 507 ``storage_ceiling``, which a
    client must not retry, instead of the retryable 503 history pause.
    """

    from zerg.services.historical_admission import committed_bytes_since_snapshot
    from zerg.services.historical_admission import committed_source_bytes_since_snapshot
    from zerg.services.historical_admission import evaluate_historical_admission
    from zerg.services.historical_admission import small_write_headroom_bytes
    from zerg.services.historical_admission import tenant_stored_bytes_ceiling
    from zerg.services.storage_telemetry_snapshot import get_storage_telemetry_snapshot

    snapshot = get_storage_telemetry_snapshot()
    stored_ceiling_enabled = enforce_stored_ceiling and tenant_stored_bytes_ceiling() > 0
    refreshed_at = getattr(snapshot, "refreshed_at_monotonic", None)
    usable = not stored_ceiling_enabled or (snapshot.fresh and snapshot.last_error is None)
    decision = evaluate_historical_admission(
        root=storage_v2_root(),
        admitted_bytes=admitted_bytes,
        stored_bytes=snapshot.total_stored_bytes if usable else None,
        history_source_bytes=getattr(snapshot, "history_source_bytes", None) if usable else None,
        committed_source_since_snapshot=committed_source_bytes_since_snapshot(refreshed_at),
        enforce_stored_ceiling=enforce_stored_ceiling,
        enforce_byte_budget=lane == "repair",
        import_history=import_history,
        committed_since_snapshot=committed_bytes_since_snapshot(refreshed_at),
        ceiling_headroom_bytes=small_write_headroom_bytes() if small_write else 0,
    )
    if decision.admitted:
        return
    if small_write and decision.reason == "stored_byte_ceiling":
        from zerg.metrics import historical_admission_rejections_total

        historical_admission_rejections_total.labels(path=path, reason=decision.reason).inc()
        raise _http_error(
            status.HTTP_507_INSUFFICIENT_STORAGE,
            STORAGE_CEILING_CODE,
            STORAGE_CEILING_MESSAGE,
            details={"stored_bytes": decision.stored_bytes, "stored_ceiling_bytes": decision.stored_ceiling_bytes},
        )
    _raise_historical_storage_backpressure(decision, path=path, lane=lane)


STORAGE_CEILING_CODE = "storage_ceiling"
STORAGE_CEILING_MESSAGE = (
    "This workspace is out of storage, so the image was not saved. Send the message without it, or ask the operator to raise the limit."
)


def _declared_body_bytes(request: Request) -> int:
    """The request's Content-Length, or 0 when it is absent or not a number."""
    try:
        return max(0, int(request.headers.get("content-length") or 0))
    except ValueError:
        return 0


def _record_committed_storage_bytes(committed_bytes: int, *, source_bytes: int = 0) -> None:
    from zerg.services.historical_admission import record_committed_storage_bytes
    from zerg.services.storage_telemetry_snapshot import get_storage_telemetry_snapshot

    snapshot = get_storage_telemetry_snapshot()
    record_committed_storage_bytes(
        committed_bytes,
        source_bytes=source_bytes,
        snapshot_refreshed_at=getattr(snapshot, "refreshed_at_monotonic", None),
    )


class _EnvelopeTooLarge(Exception):
    pass


def _decode_zstd_envelope(body: bytes) -> bytes:
    """Decompress a zstd envelope, bounding output and decoder memory.

    The compressed body is already capped at ``MAX_WIRE_BODY_BYTES``; that cap
    says nothing about what it expands to. Output is read in bounded chunks and
    refused once it would exceed the same limit, so a small body cannot expand
    into a large allocation. Anything that is not a sequence of complete zstd
    frames raises ``zstandard.ZstdError``.
    """
    decompressor = zstandard.ZstdDecompressor(max_window_size=_ZSTD_MAX_WINDOW_BYTES)
    decoded = bytearray()
    with decompressor.stream_reader(body, read_across_frames=True) as reader:
        while chunk := reader.read(_ZSTD_READ_CHUNK_BYTES):
            if len(decoded) + len(chunk) > MAX_WIRE_BODY_BYTES:
                raise _EnvelopeTooLarge
            decoded.extend(chunk)
    return bytes(decoded)


async def _read_bounded_json(request: Request) -> dict[str, Any]:
    content_encoding = request.headers.get("content-encoding", "identity").strip().lower() or "identity"
    if content_encoding not in ENVELOPE_CONTENT_ENCODINGS:
        raise _http_error(
            status.HTTP_415_UNSUPPORTED_MEDIA_TYPE,
            "unsupported_content_encoding",
            f"Storage v2 accepts {', '.join(ENVELOPE_CONTENT_ENCODINGS)} envelope bodies.",
        )
    content_length = request.headers.get("content-length")
    if content_length is not None:
        try:
            declared = int(content_length)
        except ValueError as exc:
            raise _http_error(status.HTTP_400_BAD_REQUEST, "invalid_content_length", "Content-Length is invalid.") from exc
        if declared < 0 or declared > MAX_WIRE_BODY_BYTES:
            raise _http_error(
                status.HTTP_413_REQUEST_ENTITY_TOO_LARGE,
                "storage_envelope_too_large",
                f"Storage-v2 wire body exceeds {MAX_WIRE_BODY_BYTES} bytes.",
            )

    body = bytearray()
    async for chunk in request.stream():
        if len(body) + len(chunk) > MAX_WIRE_BODY_BYTES:
            raise _http_error(
                status.HTTP_413_REQUEST_ENTITY_TOO_LARGE,
                "storage_envelope_too_large",
                f"Storage-v2 wire body exceeds {MAX_WIRE_BODY_BYTES} bytes.",
            )
        body.extend(chunk)
    if content_encoding == "zstd":
        try:
            body = await asyncio.to_thread(_decode_zstd_envelope, bytes(body))
        except _EnvelopeTooLarge as exc:
            raise _http_error(
                status.HTTP_413_REQUEST_ENTITY_TOO_LARGE,
                "storage_envelope_too_large",
                f"Storage-v2 envelope decodes past {MAX_WIRE_BODY_BYTES} bytes.",
            ) from exc
        except zstandard.ZstdError as exc:
            raise _http_error(
                status.HTTP_400_BAD_REQUEST,
                "invalid_content_encoding",
                "Storage-v2 body is not valid zstd.",
            ) from exc
    try:
        decoded = await asyncio.to_thread(fast_json.loads, body)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise _http_error(status.HTTP_400_BAD_REQUEST, "invalid_json", "Storage-v2 body is not valid JSON.") from exc
    if not isinstance(decoded, dict):
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_envelope", "Storage-v2 body must be an object.")
    return decoded


async def _read_bounded_bytes(request: Request, *, maximum: int) -> bytes:
    content_encoding = request.headers.get("content-encoding", "identity").strip().lower()
    if content_encoding not in {"", "identity"}:
        raise _http_error(
            status.HTTP_415_UNSUPPORTED_MEDIA_TYPE,
            "unsupported_content_encoding",
            "Storage v2 media accepts identity encoding only.",
        )
    declared = request.headers.get("content-length")
    if declared is not None:
        try:
            size = int(declared)
        except ValueError as exc:
            raise _http_error(status.HTTP_400_BAD_REQUEST, "invalid_content_length", "Content-Length is invalid.") from exc
        if not 0 < size <= maximum:
            raise _http_error(
                status.HTTP_413_REQUEST_ENTITY_TOO_LARGE,
                "media_object_too_large",
                f"Storage-v2 media object must contain 1 through {maximum} bytes.",
            )
    body = bytearray()
    async for chunk in request.stream():
        if len(body) + len(chunk) > maximum:
            raise _http_error(
                status.HTTP_413_REQUEST_ENTITY_TOO_LARGE,
                "media_object_too_large",
                f"Storage-v2 media object exceeds {maximum} bytes.",
            )
        body.extend(chunk)
    if not body:
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "empty_media_object", "Media object cannot be empty.")
    return bytes(body)


def _select_provider_title(facts: list[dict[str, Any]]) -> tuple[str, str] | None:
    """Pick the winning provider/user session title and provenance in this batch.

    User-authored renames (``payload.source == "user"``, such as Claude
    ``/rename`` custom-title records) outrank provider-generated titles and
    take the newest rename. Otherwise take the oldest provider-generated title
    in the batch.
    """
    from zerg.provider_contract.session_title import sanitize_timeline_title

    titled = [fact for fact in facts if fact["kind"] == "session.title" and isinstance(fact["payload"].get("title"), str)]
    user_facts = sorted(
        (fact for fact in titled if str(fact["payload"].get("source") or "").strip().lower() == "user"),
        key=lambda fact: int(fact["source_position"]),
        reverse=True,
    )
    for fact in user_facts:
        title = sanitize_timeline_title(fact["payload"]["title"], max_words=6)
        if title:
            return title, "user"

    provider_facts = sorted(
        (fact for fact in titled if str(fact["payload"].get("source") or "").strip().lower() != "user"),
        key=lambda fact: int(fact["source_position"]),
    )
    for fact in provider_facts:
        title = sanitize_timeline_title(fact["payload"]["title"], max_words=6)
        if title:
            return title, "provider"

    # Subagent sidecars (e.g. Claude agent-*.meta.json) carry a concise
    # provider-authored description; freeze it as the child's provider anchor
    # so subagent sessions never inherit raw prompt boilerplate as their title.
    for fact in sorted(
        (fact for fact in facts if fact["kind"] == "delegation.metadata"),
        key=lambda fact: int(fact["source_position"]),
    ):
        payload = fact.get("payload")
        if not isinstance(payload, dict):
            continue
        meta = payload.get("metadata") if isinstance(payload.get("metadata"), dict) else payload
        raw_desc = (meta.get("description") or meta.get("agent_nickname")) if isinstance(meta, dict) else None
        if isinstance(raw_desc, str) and raw_desc.strip():
            title = sanitize_timeline_title(raw_desc, max_words=10)
            if title:
                return title, "provider"
    return None


def _first_provider_title(facts: list[dict[str, Any]]) -> str | None:
    """Compatibility helper returning only the selected title string."""
    selected = _select_provider_title(facts)
    return selected[0] if selected is not None else None


async def _apply_provider_title(
    catalogd: Any,
    session_id: UUID,
    title: str,
    *,
    source: str = "provider",
) -> None:
    """Store a provider-generated or user-authored title anchor on the session."""
    resolved_source = "user" if str(source or "").strip().lower() == "user" else "provider"
    await catalogd.call(
        "storage.session.title.complete.v2",
        {
            "session_id": str(session_id),
            "title": title,
            "completed_at": datetime.now(UTC).isoformat(),
            "source": resolved_source,
        },
        timeout_seconds=_STORAGE_COMMIT_CATALOG_TIMEOUT_SECONDS,
    )


def _conversation_resets(render_spec: RenderObjectSpec | None) -> list[dict[str, str | None]]:
    """Extract native-id rotations from conversation_reset boundary records.

    The engine emits a ``branch_kind="conversation_reset"`` render record when a
    provider rotates its native session id inside the same transcript (raw
    ``claude --resume`` outside Longhouse). Both ids ride in the record's
    ``tool_input_json``; the catalog commit uses them to alias the new native id
    back to this session so it resolves on the group-A read path.
    """

    if render_spec is None:
        return []
    resets: list[dict[str, str | None]] = []
    seen: set[tuple[str | None, str]] = set()
    for record in render_spec.records:
        if record.branch_kind != "conversation_reset" or not isinstance(record.tool_input_json, dict):
            continue
        new_id = str(record.tool_input_json.get("provider_session_id") or "").strip()
        previous_id = str(record.tool_input_json.get("previous_provider_session_id") or "").strip() or None
        if not new_id:
            continue
        key = (previous_id, new_id)
        if key in seen:
            continue
        seen.add(key)
        resets.append({"previous_provider_session_id": previous_id, "provider_session_id": new_id})
        if len(resets) == 32:  # matches the RPC bound; one rotation per epoch in practice
            break
    return resets


def _authenticated_machine_id(auth_token: DeviceToken | object | None, payload: dict[str, Any]) -> str:
    auth_token = caller_principal(auth_token)
    if auth_token is not None:
        machine_id = getattr(auth_token, "device_id", None)
    else:
        machine_id = payload.get("machine_id")
    return canonical_text(machine_id, "machine_id", 255)


def _validated_receipt(
    value: object,
    *,
    expected_envelope_id: str,
    expected_object_hash: str | None = None,
) -> dict[str, object]:
    if not isinstance(value, dict) or value.get("raw_state") != "durable":
        raise CatalogUnavailable("catalog returned an invalid durable receipt")
    try:
        receipt = DurableReceipt(
            envelope_id=value["envelope_id"],
            object_hash=value["object_hash"],
            commit_seq=int(value["commit_seq"]),
            render_state=value["render_state"],
            media_state=value["media_state"],
            missing_media_hashes=tuple(value["missing_media_hashes"]),
        ).as_wire()
    except (KeyError, TypeError, ValueError) as exc:
        raise CatalogUnavailable("catalog returned an invalid durable receipt") from exc
    if receipt != value:
        raise CatalogUnavailable("catalog durable receipt is not canonical")
    if receipt["envelope_id"] != expected_envelope_id:
        raise CatalogUnavailable("catalog durable receipt envelope identity does not match the request")
    if expected_object_hash is not None and receipt["object_hash"] != expected_object_hash:
        raise CatalogUnavailable("catalog durable receipt object identity does not match the sealed object")
    return receipt


async def _dispose_rejected_sealed_objects(
    catalogd,
    *,
    tenant_id: str,
    session_id: UUID,
    raw_workers: RawObjectWorkerPool,
    render_workers: RenderObjectWorkerPool,
    sealed,
    sealed_render,
) -> None:
    """Remove only native bytes that the fenced catalog does not reference.

    The session tombstone prevents a later native commit for this session. The
    fenced manifest protects accepted objects and replays that reused their bytes.
    """

    candidates = [
        ("raw", sealed.object_path, sealed.object_hash),
    ]
    if sealed_render is not None:
        candidates.append(("render", sealed_render.object_path, sealed_render.object_hash))
    unreferenced = set(candidates)
    after_kind = None
    after_key = None
    try:
        while True:
            page = await catalogd.call(
                "storage.session.purge_manifest.v2",
                {
                    "session_id": str(session_id),
                    "after_kind": after_kind,
                    "after_key": after_key,
                    "limit": _RENDER_MANIFEST_LIMIT,
                },
                timeout_seconds=_STORAGE_COMMIT_CATALOG_TIMEOUT_SECONDS,
            )
            manifest_tenant = page.get("tenant_id")
            if page.get("deleted") is not True or (manifest_tenant is not None and manifest_tenant != tenant_id):
                logger.warning("not disposing rejected storage objects: catalog purge fence is not authoritative")
                return
            rows = page.get("objects")
            if not isinstance(rows, list):
                logger.warning("not disposing rejected storage objects: catalog purge manifest is malformed")
                return
            if manifest_tenant is None and rows:
                logger.warning("not disposing rejected storage objects: stored objects have no tenant identity")
                return
            for row in rows:
                if not isinstance(row, dict):
                    logger.warning("not disposing rejected storage objects: catalog purge row is malformed")
                    return
                kind = row.get("kind")
                if kind == "media":
                    continue
                if kind not in {"raw", "render"}:
                    logger.warning("not disposing rejected storage objects: catalog object kind is unknown")
                    return
                path = row.get("object_path")
                object_hash = row.get("object_hash")
                if not isinstance(path, str) or not isinstance(object_hash, str):
                    logger.warning("not disposing rejected storage objects: catalog object reference is malformed")
                    return
                unreferenced.discard((kind, path, object_hash))
            if not unreferenced:
                return
            has_more = page.get("has_more")
            if has_more is False:
                break
            if has_more is not True or not rows:
                logger.warning("not disposing rejected storage objects: catalog purge pagination is malformed")
                return
            last = rows[-1]
            if not isinstance(last, dict) or not isinstance(last.get("kind"), str) or not isinstance(last.get("key"), str):
                logger.warning("not disposing rejected storage objects: catalog purge cursor is malformed")
                return
            after_kind = last["kind"]
            after_key = last["key"]
    except (CatalogRemoteError, CatalogUnavailable) as exc:
        logger.warning("not disposing rejected storage objects: catalog reference check failed: %s", exc)
        return

    stores = {
        "raw": FilesystemImmutableObjectStore(raw_workers.root, tenant_id=tenant_id),
        "render": FilesystemImmutableObjectStore(render_workers.root, tenant_id=tenant_id),
    }
    for kind, path, object_hash in candidates:
        if (kind, path, object_hash) not in unreferenced:
            continue
        try:
            await asyncio.to_thread(
                stores[kind].delete_verified,
                tenant_id=tenant_id,
                key=path,
                sha256=object_hash,
            )
        except (ObjectStoreError, OSError) as exc:
            # A verified delete failure preserves the bytes; it must not turn a
            # terminal catalog rejection into an acknowledgement or a guess.
            logger.warning("could not dispose rejected %s object %s: %s", kind, path, exc)


def _raise_catalog_error(exc: CatalogRemoteError) -> None:
    status_code = {
        "invalid_request": status.HTTP_422_UNPROCESSABLE_ENTITY,
        "source_epoch_conflict": status.HTTP_409_CONFLICT,
        "media_unavailable": status.HTTP_409_CONFLICT,
        "session_deleted": status.HTTP_410_GONE,
    }.get(exc.code, status.HTTP_503_SERVICE_UNAVAILABLE)
    headers: dict[str, str] | None = None
    if exc.code == "resource_exhausted" and exc.retryable:
        headers = {
            "X-Longhouse-Storage-Backpressure": "storage_lane_busy",
            "X-Longhouse-Storage-Lane": "catalog",
        }
        if exc.retry_after_ms is not None and exc.retry_after_ms > 0:
            headers["Retry-After"] = str((exc.retry_after_ms + 999) // 1000)
    raise _http_error(status_code, exc.code, str(exc), details=exc.details, headers=headers) from exc


def _media_content_type(request: Request) -> str:
    value = (request.headers.get("content-type") or "application/octet-stream").split(";", 1)[0].strip().lower()
    return canonical_text(value, "Content-Type", 255)


@router.post("/media/claims")
async def claim_storage_v2_media(
    request: Request,
    auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    """Return the exact media hashes that still need verified immutable bytes."""

    payload = await _read_bounded_json(request)
    if set(payload) != {"items"} or not isinstance(payload["items"], list):
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_media_claim", "Media claim fields are invalid.")
    items = payload["items"]
    if len(items) > _MAX_MEDIA_CLAIMS:
        raise _http_error(
            status.HTTP_422_UNPROCESSABLE_ENTITY,
            "invalid_media_claim",
            f"Media claims contain more than {_MAX_MEDIA_CLAIMS} objects.",
        )
    metadata: dict[str, tuple[str, int]] = {}
    rejected: list[dict[str, str]] = []
    for item in items:
        try:
            if not isinstance(item, dict) or set(item) != {"sha256", "mime_type", "byte_size"}:
                raise ValueError("invalid_fields")
            media_hash = lower_hash(item["sha256"], "sha256")
            mime_type = canonical_text(item["mime_type"], "mime_type", 255)
            if allowed_media_mime_type(mime_type) is None:
                raise ValueError("unsupported_mime_type")
            byte_size = item["byte_size"]
            if type(byte_size) is not int or not 0 < byte_size <= MAX_MEDIA_BYTES:
                raise ValueError("unsupported_byte_size")
            prior = metadata.get(media_hash)
            if prior is not None and prior != (mime_type, byte_size):
                raise ValueError("conflicting_metadata")
            metadata[media_hash] = (mime_type, byte_size)
        except ValueError as exc:
            raw_hash = item.get("sha256", "") if isinstance(item, dict) else ""
            rejected.append({"sha256": str(raw_hash), "reason": str(exc)})
    if rejected:
        return {"needed": [], "present": [], "rejected": rejected}
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Storage-v2 catalog is unavailable.")
    hashes = sorted(metadata)
    try:
        result = await catalogd.call(
            "storage.media.exists.batch.v2",
            {"media_hashes": hashes, "owner_id": str(auth.owner_id)},
        )
    except CatalogRemoteError as exc:
        _raise_catalog_error(exc)
    except CatalogUnavailable as exc:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Storage-v2 catalog is unavailable.") from exc
    rows = result.get("objects")
    if not isinstance(rows, list) or len(rows) != len(hashes):
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Media manifest result is invalid.")
    needed: list[str] = []
    present: list[str] = []
    for media_hash, row in zip(hashes, rows, strict=True):
        if not isinstance(row, dict) or row.get("media_hash") != media_hash:
            raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Media manifest result is invalid.")
        state_value = row.get("state")
        if state_value == "present" and row.get("byte_size") == metadata[media_hash][1]:
            present.append(media_hash)
        elif state_value == "deleted":
            rejected.append({"sha256": media_hash, "reason": "deleted"})
        else:
            needed.append(media_hash)
    return {"needed": needed, "present": present, "rejected": rejected}


@router.put("/media/{media_hash}")
async def put_storage_v2_media(
    media_hash: str,
    request: Request,
    thumb_sha256: str | None = None,
    derived_from: str | None = None,
    width: int | None = None,
    height: int | None = None,
    auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    """Hash-verify, fsync, rename, then publish one immutable media manifest."""

    try:
        canonical_hash = lower_hash(media_hash, "media_hash")
        declared_type = _media_content_type(request)
    except ValueError as exc:
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_media_object", str(exc)) from exc
    mime_type = allowed_media_mime_type(declared_type)
    if mime_type is None:
        raise _http_error(
            status.HTTP_415_UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Media must be image/png, image/jpeg, image/webp or image/gif.",
        )
    lane = request.headers.get("X-Longhouse-Storage-Lane", "").strip().lower()
    if lane not in {"live", "repair"}:
        raise _http_error(
            status.HTTP_422_UNPROCESSABLE_ENTITY,
            "invalid_lane",
            "X-Longhouse-Storage-Lane must be live or repair.",
        )
    # The preview is uploaded before the object that names it, so a link here
    # means the store already accepted those bytes. The projection still only
    # offers a preview it can prove is present, because an object can be
    # retired later without touching the image that points at it.
    thumb_hash = lower_hash(thumb_sha256, "thumb_sha256") if thumb_sha256 else None
    # A preview names the image it came from. The read requires the two to agree,
    # so a client cannot borrow someone else's preview by naming its hash.
    derived = lower_hash(derived_from, "derived_from") if derived_from else None
    for name, value in (("width", width), ("height", height)):
        if value is not None and not 1 <= value <= 100_000:
            raise _http_error(
                status.HTTP_422_UNPROCESSABLE_ENTITY,
                "invalid_media_object",
                f"{name} must be an integer from 1 through 100000",
            )
    if thumb_hash == canonical_hash:
        raise _http_error(
            status.HTTP_422_UNPROCESSABLE_ENTITY,
            "invalid_media_object",
            "a media object cannot be its own preview",
        )
    workers = get_raw_object_worker_pool()
    try:
        async with workers.admission(lane):
            data = await _read_bounded_bytes(request, maximum=MAX_MEDIA_BYTES)
        body_hash = await asyncio.to_thread(lambda: hashlib.sha256(data).hexdigest())
        if body_hash != canonical_hash:
            raise MediaObjectValidationError("media bytes do not match media_hash")
        catalogd = get_catalogd_client()
        if catalogd is None:
            raise CatalogUnavailable("catalogd is not supervised")
        if lane == "repair":
            try:
                decoded = await workers.read_media(
                    media_object_relative_path(canonical_hash).as_posix(),
                    canonical_hash,
                    lane="repair",
                )
            except (RawObjectWorkerError, MediaObjectCorruptError):
                decoded = None
            if decoded is not None and decoded.data == data:
                replay = await catalogd.call(
                    "storage.media.commit.v2",
                    {
                        "media_hash": canonical_hash,
                        "state": "present",
                        "mime_type": mime_type,
                        "byte_size": len(data),
                        "object_path": media_object_relative_path(canonical_hash).as_posix(),
                        "session_refs": [],
                        "observed_at": datetime.now(UTC).isoformat(),
                        "thumb_hash": thumb_hash,
                        "derived_from": derived,
                        "width": width,
                        "height": height,
                    },
                    timeout_seconds=_STORAGE_COMMIT_CATALOG_TIMEOUT_SECONDS,
                )
                return {
                    "v": 2,
                    "sha256": canonical_hash,
                    "mime_type": replay["media"]["mime_type"] or mime_type,
                    "byte_size": len(data),
                    "created": False,
                    "commit_seq": replay.get("commit_seq"),
                }
        await _admit_historical_storage(
            admitted_bytes=len(data),
            path="storage_v2_media",
            lane=lane,
            import_history=_is_history_import(request, lane),
        )
        async with workers.admission(lane):
            sealed = await workers.seal_media(
                MediaObjectSpec(media_hash=canonical_hash, mime_type=mime_type, data=data),
                lane=lane,
            )
        result = await catalogd.call(
            "storage.media.commit.v2",
            {
                "media_hash": sealed.media_hash,
                "state": "present",
                "mime_type": sealed.mime_type,
                "byte_size": sealed.byte_size,
                "object_path": sealed.object_path,
                "session_refs": [],
                "observed_at": datetime.now(UTC).isoformat(),
                "thumb_hash": thumb_hash,
                "derived_from": derived,
                "width": width,
                "height": height,
            },
            timeout_seconds=_STORAGE_COMMIT_CATALOG_TIMEOUT_SECONDS,
        )
        # An image that arrives after the rows naming it changes those rows:
        # wake their pages (their transcript revision moved in the commit).
        if result.get("created") is True:
            _record_committed_storage_bytes(int(sealed.byte_size), source_bytes=int(sealed.byte_size))
        if result.get("changed"):
            _announce_media_arrival(result.get("affected_session_ids") or ())
    except CatalogRemoteError as exc:
        _raise_catalog_error(exc)
    except CatalogUnavailable as exc:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Storage-v2 catalog is unavailable.") from exc
    except RawObjectWorkerBusy as exc:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "storage_lane_busy", "Media storage lane is full.") from exc
    except (RawObjectWorkerError, MediaObjectCorruptError) as exc:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "storage_worker_unavailable", "Media seal failed.") from exc
    except MediaObjectValidationError as exc:
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_media_object", str(exc)) from exc
    media = result.get("media")
    if not isinstance(media, dict) or media.get("state") != "present" or media.get("media_hash") != canonical_hash:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Media manifest commit is invalid.")
    return {
        "v": 2,
        "sha256": canonical_hash,
        "mime_type": media["mime_type"],
        "byte_size": media["byte_size"],
        "created": result.get("created") is True,
        "commit_seq": result.get("commit_seq"),
    }


# Media is served from the app's own origin, and its bytes come from
# transcripts. Opened directly, it must render as an image or not at all: no
# script, no forms, no subresources, and an opaque origin that holds no cookie.
MEDIA_CONTENT_SECURITY_POLICY = "default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; sandbox"


def media_safety_headers(mime_type: object) -> tuple[str, dict[str, str]]:
    """The served content type and the headers that keep media inert.

    A raster type on the allowlist is served as itself. Anything else (a blob
    stored before uploads were limited to raster images) is served as a
    download the browser will not render.
    """
    headers = {
        "X-Content-Type-Options": "nosniff",
        "Content-Security-Policy": MEDIA_CONTENT_SECURITY_POLICY,
    }
    served = allowed_media_mime_type(mime_type)
    if served is None:
        headers["Content-Disposition"] = "attachment"
        return "application/octet-stream", headers
    return served, headers


def media_blob_response(media_hash: str, mime_type: object, byte_size: int, content: bytes | None = None) -> Response:
    """One immutable, content-addressed blob (or its HEAD, without content).

    The bytes behind a hash never change, so a client may keep them for as long
    as it likes; without that, every timeline navigation refetches megabytes of
    screenshots. ``private`` because the route is owner-scoped and a shared
    cache must never hand one tenant's image to another.
    """
    media_type, safety = media_safety_headers(mime_type)
    return Response(
        content=content,
        status_code=status.HTTP_200_OK,
        media_type=media_type,
        headers={
            "Content-Length": str(byte_size),
            "X-Media-Sha256": media_hash,
            "ETag": f'"{media_hash}"',
            "Cache-Control": "private, max-age=31536000, immutable",
            **safety,
        },
    )


async def read_storage_v2_media_manifest(media_hash: str, *, owner_id: int) -> tuple[str, dict[str, object]]:
    try:
        canonical_hash = lower_hash(media_hash, "media_hash")
    except ValueError as exc:
        raise _http_error(status.HTTP_404_NOT_FOUND, "media_not_found", "Media object was not found.") from exc
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Storage-v2 catalog is unavailable.")
    try:
        result = await catalogd.call(
            "storage.media.read.v2",
            {"media_hash": canonical_hash, "session_id": None, "owner_id": str(owner_id), "limit": 1},
            # A timeline renders many images at once, and the catalog's default
            # one-second RPC deadline expires under ordinary write load: a real
            # page then shows intermittent "media unavailable" for bytes that
            # are present. This is an interactive read with its own bound, like
            # the session-detail snapshot.
            timeout_seconds=_MEDIA_MANIFEST_CATALOG_TIMEOUT_SECONDS,
        )
        media = result.get("media")
        if result.get("found") is not True or not isinstance(media, dict) or media.get("state") != "present":
            raise _http_error(status.HTTP_404_NOT_FOUND, "media_not_found", "Media object was not found.")
    except CatalogRemoteError as exc:
        _raise_catalog_error(exc)
    except CatalogUnavailable as exc:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Storage-v2 catalog is unavailable.") from exc
    return canonical_hash, media


async def read_storage_v2_media_bytes(media_hash: str, *, owner_id: int) -> tuple[str, dict[str, object], bytes]:
    """Read one verified media object from the storage-v2 store.

    Both the machine caller and the browser read the same store, so the
    verification and the failure vocabulary live here once.
    """
    canonical_hash, media = await read_storage_v2_media_manifest(media_hash, owner_id=owner_id)
    try:
        decoded = await get_raw_object_worker_pool().read_media(str(media["object_path"]), canonical_hash)
    except RawObjectWorkerBusy as exc:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "storage_lane_busy", "Media read lane is full.") from exc
    except (KeyError, RawObjectWorkerError, MediaObjectCorruptError, MediaObjectValidationError) as exc:
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "media_read_failed", "Media object failed verification.") from exc
    return canonical_hash, media, decoded.data


@router.get("/media/{media_hash}/blob")
async def get_storage_v2_media(
    media_hash: str,
    auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> Response:
    canonical_hash, media, data = await read_storage_v2_media_bytes(media_hash, owner_id=auth.owner_id)
    return media_blob_response(canonical_hash, media["mime_type"], len(data), data)


@router.head("/media/{media_hash}")
async def head_storage_v2_media(
    media_hash: str,
    auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> Response:
    canonical_hash, media = await read_storage_v2_media_manifest(media_hash, owner_id=auth.owner_id)
    return media_blob_response(canonical_hash, media["mime_type"], int(media["byte_size"]))


@router.get("/capabilities")
async def storage_v2_capabilities(
    request: Request,
    auth_token: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    settings = get_settings()
    payload_machine = request.headers.get("X-Longhouse-Machine-Id") or request.query_params.get("machine_id")
    try:
        machine_id = _authenticated_machine_id(auth_token, {"machine_id": payload_machine})
    except ValueError as exc:
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_machine", str(exc)) from exc
    return {
        "protocol_version": 2,
        "cutover": STORAGE_V2_CUTOVER,
        "tenant_id": settings.archive_primary_tenant_id,
        "machine_id": machine_id,
        "ingest_path": "/api/agents/storage/v2/envelopes",
        "max_wire_body_bytes": MAX_WIRE_BODY_BYTES,
        "envelope_content_encodings": list(ENVELOPE_CONTENT_ENCODINGS),
        "envelope_record_encodings": list(ENVELOPE_RECORD_ENCODINGS),
        "max_raw_record_bytes": MAX_RECORD_BYTES,
        "max_records": MAX_RECORDS,
        "media_claim_path": "/api/agents/storage/v2/media/claims",
        "media_upload_path_template": "/api/agents/storage/v2/media/{sha256}",
        # A machine with no local shipping state asks here what the host already holds.
        "source_resume_path": "/api/agents/storage/v2/sources/resume",
        "max_source_resume_sources": SOURCE_RESUME_MAX_SOURCES,
        "max_media_bytes": MAX_MEDIA_BYTES,
        "max_media_claims": _MAX_MEDIA_CLAIMS,
        "range_kinds": ["byte_offset", "record_ordinal"],
        "lanes": ["live", "repair"],
        "lane_header": "X-Longhouse-Storage-Lane",
        # Host-normalized transcripts Phase 4: this host renders witnessed
        # envelopes from raw, so the Machine Agent need not ship its render.
        "host_render": _host_renders(),
        # Phase 5: render records may carry canonical item facts.
        "render_item_facts": True,
    }


def _host_renders() -> bool:
    from zerg.services.render_shadow import host_authority_enabled
    from zerg.services.render_shadow import normalizer_binary
    from zerg.services.render_shadow import rebuild_context
    from zerg.services.render_shadow import render_shadow_enabled

    return host_authority_enabled() and normalizer_binary() is not None and (render_shadow_enabled() or rebuild_context() is not None)


class SourceResumeSource(BaseModel):
    model_config = ConfigDict(extra="forbid")

    provider: str = Field(min_length=1, max_length=32)
    opaque_source_id: str = Field(min_length=1, max_length=4_096)
    range_kind: Literal["byte_offset", "record_ordinal"]


class SourceResumeRequest(BaseModel):
    model_config = ConfigDict(extra="forbid")

    sources: list[SourceResumeSource] = Field(min_length=1, max_length=SOURCE_RESUME_MAX_SOURCES)


@router.post("/sources/resume")
async def storage_v2_source_resume(
    body: SourceResumeRequest,
    auth_token: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    """Report, per source, the open epoch and prefix evidence this machine already has on the host.

    Read-only and scoped to the authenticated machine: a source that is not this
    machine's reads as not found, so nothing about other machines is revealed.
    """

    machine_id = _authenticated_machine_id(auth_token, {})
    tenant_id = canonical_text(get_settings().archive_primary_tenant_id, "tenant_id", 255)
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Storage-v2 catalog is temporarily unavailable.",
        )
    try:
        result = await catalogd.call(
            "storage.source_resume.read.v2",
            {
                "tenant_id": tenant_id,
                "machine_id": machine_id,
                "sources": [source.model_dump() for source in body.sources],
            },
        )
    except CatalogRemoteError as exc:
        _raise_catalog_error(exc)
    except CatalogUnavailable as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Storage-v2 catalog is temporarily unavailable.",
        ) from exc
    sources = result.get("sources")
    if not isinstance(sources, list) or len(sources) != len(body.sources):
        raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Source resume answer is invalid.")
    for item in sources:
        epoch = item.get("source_epoch") if isinstance(item, dict) else None
        if isinstance(epoch, dict) and epoch.get("machine_id") != machine_id:
            raise _http_error(status.HTTP_503_SERVICE_UNAVAILABLE, "catalog_unavailable", "Source resume answer is invalid.")
    return {
        "v": 1,
        "sources": sources,
        "commit_seq": result.get("commit_seq"),
        "observed_at": result.get("observed_at"),
    }


@router.get("/source-epochs/{source_epoch}/manifest")
async def storage_v2_source_epoch_manifest(
    source_epoch: UUID,
    after_position: int | None = Query(None, ge=0),
    limit: int = Query(1000, ge=1, le=1000),
    auth_token: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    """Return bounded per-range proof for one authenticated machine source."""

    machine_id = _authenticated_machine_id(auth_token, {})
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Storage-v2 catalog is temporarily unavailable.",
        )
    try:
        result = await catalogd.call(
            "storage.source_epoch.manifest.v2",
            {
                "source_epoch": str(source_epoch),
                "after_position": after_position,
                "limit": limit,
            },
        )
    except CatalogRemoteError as exc:
        _raise_catalog_error(exc)
    except CatalogUnavailable as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Storage-v2 catalog is temporarily unavailable.",
        ) from exc
    epoch = result.get("source_epoch")
    objects = result.get("objects")
    # Both branches below answer the client identically on purpose: `machine_id`
    # is bound to the authenticated device token, so a distinguishable "wrong
    # machine" reply would tell a caller that an epoch exists on someone else's
    # machine. The distinction is real and worth having, so it goes to the
    # operator's logs instead of the wire — without it, a shipper blocked on a
    # machine rename is indistinguishable from one blocked on a genuinely
    # missing epoch, which is what made the 2026-08-04 incident unprovable.
    if result.get("found") is not True or not isinstance(epoch, dict):
        logger.info(
            "storage-v2 manifest miss: no epoch row source_epoch=%s machine_id=%s",
            source_epoch,
            machine_id,
        )
        raise _http_error(status.HTTP_404_NOT_FOUND, "source_epoch_not_found", "Source epoch was not found.")
    if epoch.get("machine_id") != machine_id:
        logger.warning(
            "storage-v2 manifest miss: epoch belongs to another machine source_epoch=%s requested_by=%s owned_by=%s",
            source_epoch,
            machine_id,
            epoch.get("machine_id"),
        )
        raise _http_error(status.HTTP_404_NOT_FOUND, "source_epoch_not_found", "Source epoch was not found.")
    if not isinstance(objects, list) or any(
        not isinstance(item, dict) or item.get("machine_id") != machine_id or item.get("source_epoch") != str(source_epoch)
        for item in objects
    ):
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Source epoch manifest is invalid.",
        )
    return {
        "v": 2,
        "source_epoch": epoch,
        "objects": objects,
        "commit_seq": result.get("commit_seq"),
        "observed_at": result.get("observed_at"),
    }


# What this process has learned about each source epoch it ingests, so a
# continuing envelope skips the catalog reads whose answer is already known.
# Key: a source epoch the catalog has confirmed it knows. Value: the end of the
# newest range this process committed in it, or None.
#
# - Known: the precheck answers "no conflict" for any known epoch without
#   looking further, and an epoch stays known (its row is never removed while
#   its session lives; a deleted session's tombstone also answers "no
#   conflict"). So a known epoch skips the precheck.
# - Committed end: an envelope starting exactly where this process's last
#   new object in the epoch ended is the next one, not a replay, so it skips
#   the exists check. Replays never move it, so a run of resent envelopes is
#   still answered by the read instead of being resealed. A duplicate committed concurrently (an engine retry racing
#   its first attempt, or another API process during a handoff) is still
#   answered exactly by the commit itself, which returns the stored receipt
#   for an exact replay; the cost is a redundant content-addressed seal.
#
# The writer re-checks everything at commit either way. Keyed by the catalog
# too (its socket), so a process that talks to several catalogs (tests) never
# carries one catalog's answer to another. Bounded, oldest forgotten first;
# forgetting only costs the reads again.
_INGEST_EPOCHS_MAX = 4096
_ingest_epochs: OrderedDict[tuple[str, str], int | None] = OrderedDict()


def _epoch_key(catalogd: Any, source_epoch: str) -> tuple[str, str]:
    return (str(getattr(catalogd, "socket_path", "")), source_epoch)


def _source_epoch_is_known(catalogd: Any, source_epoch: str) -> bool:
    key = _epoch_key(catalogd, source_epoch)
    if key not in _ingest_epochs:
        return False
    _ingest_epochs.move_to_end(key)
    return True


def _remember_source_epoch(catalogd: Any, source_epoch: str, *, committed_end: int | None = None) -> None:
    key = _epoch_key(catalogd, source_epoch)
    previous = _ingest_epochs.get(key)
    if committed_end is None or (previous is not None and previous > committed_end):
        committed_end = previous
    _ingest_epochs[key] = committed_end
    _ingest_epochs.move_to_end(key)
    while len(_ingest_epochs) > _INGEST_EPOCHS_MAX:
        _ingest_epochs.popitem(last=False)


def _continues_last_commit(catalogd: Any, source_epoch: str, range_start: int) -> bool:
    return _ingest_epochs.get(_epoch_key(catalogd, source_epoch)) == range_start


def reset_ingest_caches_for_test() -> None:
    _ingest_epochs.clear()


async def _precheck_source_epoch(*, tenant_id: str, machine_id: str, payload: dict[str, Any]) -> bool:
    """Refuse an envelope whose new source epoch cannot open, before parse, seal or a writer slot.

    Same 409 and details the writer's commit would produce. Anything this cannot read
    cheaply (malformed identity, older catalog) falls through to the normal path, which
    stays authoritative. An epoch the catalog already confirmed is not asked about again.

    Returns True only when the catalog answered that the epoch is new: then no envelope
    of it had committed when it looked, and the exists check has nothing to find.
    """

    if payload.get("tenant_id") != tenant_id or payload.get("machine_id") != machine_id:
        return False  # parse rejects an identity mismatch before any catalog work
    try:
        params = {
            "tenant_id": tenant_id,
            "machine_id": machine_id,
            "provider": canonical_text(payload["provider"], "provider", 32),
            "opaque_source_id": canonical_text(payload["opaque_source_id"], "opaque_source_id", 4_096),
            "session_id": str(canonical_uuid(payload["session_id"], "session_id")),
            "source_epoch": str(canonical_uuid(payload["source_epoch"], "source_epoch")),
            "predecessor_source_epoch": (
                str(canonical_uuid(payload["predecessor_source_epoch"], "predecessor_source_epoch"))
                if payload["predecessor_source_epoch"] is not None
                else None
            ),
        }
    except (KeyError, TypeError, ValueError):
        return False
    catalogd = get_catalogd_client()
    if catalogd is None or _source_epoch_is_known(catalogd, params["source_epoch"]):
        return False
    try:
        result = await catalogd.call("storage.source_epoch.precheck.v2", params)
    except CatalogRemoteError as exc:
        if exc.code == "source_epoch_conflict":
            _raise_catalog_error(exc)
        # Any other answer (invalid_request, busy lane) leaves the decision to the writer.
        return False
    except CatalogUnavailable:
        return False
    if result.get("source_epoch_known") is True:
        _remember_source_epoch(catalogd, params["source_epoch"])
    return result.get("source_epoch_known") is False


_ENVELOPE_COMMIT_SLOW_MS = float(os.getenv("LONGHOUSE_STORAGE_COMMIT_SLOW_MS", "1000"))


class _CommitTimer:
    """Where one envelope commit's wall time went, logged when it was slow.

    A commit is a chain of awaits: two admissions, body read, parse, catalog
    reads, enrichment, two seals and several catalog writes. Nothing showed
    which of them an envelope waited on, so throughput could not be explained
    from the server's side. Set LONGHOUSE_STORAGE_COMMIT_SLOW_MS=0 to log all.
    """

    def __init__(self) -> None:
        self._started = self._last = monotonic()
        self._stages: dict[str, float] = {}

    @property
    def started(self) -> float:
        return self._started

    def stages_ms(self) -> dict[str, float]:
        return dict(self._stages)

    def mark(self, name: str) -> None:
        now = monotonic()
        self._stages[name] = self._stages.get(name, 0.0) + (now - self._last) * 1000.0
        self._last = now

    def log_if_slow(self, lane: str) -> None:
        total_ms = (monotonic() - self._started) * 1000.0
        if total_ms < _ENVELOPE_COMMIT_SLOW_MS:
            return
        self.mark("rest")
        breakdown = " ".join(f"{name}={value:.0f}ms" for name, value in sorted(self._stages.items(), key=lambda item: -item[1]))
        logger.warning("storage_envelope_commit took %.0fms: %s lane=%s", total_ms, breakdown, lane)


def _announce_media_arrival(session_ids) -> None:
    """Wake the pages of sessions whose rows name an image that just arrived, and re-materialize those rows."""

    session_ids = list(session_ids)
    for session_id in session_ids:
        _publish_storage_ingest_wake(session_id=str(session_id), provider="", events_inserted=0)
    # The rows naming the image are not known here; they are almost always the newest.
    enqueue_transcripts(lambda: [(session_id, CURRENT_TURN) for session_id in session_ids], hook="media_arrival")


def _ingest_transcript_places(
    session_id: UUID,
    committed: dict[str, Any],
    render_manifest: dict[str, Any] | None,
    provider_facts: Any,
    parent_session_id: object = None,
) -> list[tuple[Any, str | None]]:
    """Where an ingest commit can first change its session's transcript, and its parent's (``enqueue_transcripts``)."""

    places: list[tuple[Any, str | None]] = [(session_id, ingest_from_place(committed, render_manifest, provider_facts))]
    if isinstance(parent_session_id, str) and parent_session_id and parent_session_id != str(session_id):
        # A child's delegation state is shown on the parent's rows of the
        # turn that is running it; the parent cannot name the row.
        places.append((parent_session_id, CURRENT_TURN))
    return places


def _publish_storage_ingest_wake(
    *,
    session_id: str,
    provider: str,
    events_inserted: int,
    parent_session_id: str | None = None,
    trace: dict[str, float | None] | None = None,
    commit_fields: dict[str, object] | None = None,
) -> None:
    """Wake the focused session and timeline subscribers after state-changing ingest work.

    ``commit_fields`` ride only the focused session's wake: the commit's
    transcript revision and catalog commit, and its rows or why it has none
    (``zerg.services.wake_rows``).
    """
    from zerg.services.session_pubsub import TOPIC_TIMELINE
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import topic_session

    payload = {
        "session_id": session_id,
        "kind": "ingest",
        "events_inserted": events_inserted,
        "provider": provider,
        "source": "storage_v2",
        "server_fanout_at_ms": int(datetime.now(UTC).timestamp() * 1000),
    }
    bus = get_pubsub()
    # The transcript latency trace (zerg/speed/transcript_latency.py) rides
    # only on the focused session's wake: that is the frame a viewer paints.
    bus.publish(topic_session(session_id), {**payload, **(commit_fields or {}), **({"trace": trace} if trace else {})})
    if parent_session_id and parent_session_id != session_id:
        bus.publish(
            topic_session(parent_session_id),
            {
                **payload,
                "session_id": parent_session_id,
                "kind": "ingest_dependency",
                "dependency_session_id": session_id,
            },
        )
    # The parent's card carries its children's delegation state, so a list
    # subscriber re-reads it too.
    timeline_payload = {**payload, "parent_session_id": parent_session_id} if parent_session_id else payload
    bus.publish(TOPIC_TIMELINE, timeline_payload)


# A wake carries the rows of a commit this size at most; a bigger one is catch-up.
_WAKE_ROWS_MAX_RECORDS = 200


def _wake_wire_events(render_spec: RenderObjectSpec) -> list[dict[str, object]] | None:
    """The commit's render records as the read serves them: its filters, order and wire shape.

    Built from the sealed payload's own decoding, so the records are the ones a
    read decodes. None when a record could not be served (the read skips it).
    """
    spec = decode_render_object(encode_render_object(render_spec))
    decoded = SimpleNamespace(spec=spec)
    keyed: list[tuple[tuple[int, str, str, str, str, int, int], dict[str, object]]] = []
    for record in spec.records:
        interaction_kind = getattr(record, "interaction_kind", None)
        if interaction_kind not in {INTERACTION_PROVIDER_NOTIFICATION, INTERACTION_COMPACTION_BOUNDARY} and not semantic_event_included(
            spec.provider,
            role=record.role,
            content_text=record.content_text,
            interaction_kind=interaction_kind,
            include_reasoning=True,
        ):
            continue
        if record.branch_kind == "abandoned":
            continue
        try:
            wire = _render_event_wire(spec.session_id, spec.render_generation, decoded, record, interaction_kind=interaction_kind)
        except ValueError:
            return None
        keyed.append((_render_record_order_key(decoded, record), wire))
    keyed.sort(key=lambda item: item[0])
    events = [wire for _, wire in keyed]
    superseded = superseded_tool_start_ids(events)
    return [wire for wire in events if wire.get("event_id") not in superseded]


def _wake_commit_fields(
    committed: dict[str, Any],
    *,
    session_id: UUID,
    owner_id: object,
    provider: str,
    lane: str,
    render_spec: RenderObjectSpec | None,
    media_refs: object,
) -> dict[str, object]:
    """What the focused session's wake says about its commit (see ``_publish_storage_ingest_wake``).

    Never raises: rows are an optimization, and a wake without them makes the
    client read.
    """
    from zerg.services.wake_rows import build_wake_rows
    from zerg.services.wake_rows import encode_wake_rows

    fields: dict[str, object] = {}
    revision = committed.get("transcript_revision")
    if type(revision) is int:
        fields["transcript_revision"] = revision
    if str(committed.get("commit_seq") or "").isdecimal():
        fields["catalog_commit_seq"] = int(committed["commit_seq"])
    if render_spec is None or type(revision) is not int:
        fields["rows_skipped"] = "no_render"
        return fields
    if len(render_spec.records) > _WAKE_ROWS_MAX_RECORDS:
        fields["rows_skipped"] = "too_many_rows"
        return fields
    try:
        rows, skipped = build_wake_rows(
            session_id=session_id,
            owner_id=int(str(owner_id)) if str(owner_id or "").isdecimal() else None,
            provider=provider,
            lane=lane,
            commit=committed,
            events=_wake_wire_events(render_spec),
            records=list(render_spec.records),
            media_refs=list(media_refs) if isinstance(media_refs, (list, tuple)) else None,
        )
    except Exception:  # noqa: BLE001 - see docstring
        logger.warning("wake rows failed session=%s", session_id, exc_info=True)
        rows, skipped = None, "error"
    fields.update(encode_wake_rows(str(session_id), rows, skipped))
    return fields


async def _commit_admitted_envelope(
    request: Request,
    auth_token: DeviceToken | object | None,
    *,
    lane: str,
    raw_workers: RawObjectWorkerPool,
    render_workers: RenderObjectWorkerPool,
    ship_trace: ShipTrace | None = None,
    received_at: float | None = None,
) -> dict[str, object]:
    settings = get_settings()
    tenant_id = canonical_text(settings.archive_primary_tenant_id, "tenant_id", 255)
    sealed = None
    sealed_render = None
    timer = _CommitTimer()
    try:
        # Bound body decode separately from catalog work. A slow catalog commit
        # must not retain scarce live admission and make unrelated live tips
        # look like storage-worker saturation.
        async with raw_workers.admission(lane):
            timer.mark("admission_wait")
            payload = await _read_bounded_json(request)
            timer.mark("read_body")
            machine_id = _authenticated_machine_id(auth_token, payload)
            epoch_is_new = await _precheck_source_epoch(tenant_id=tenant_id, machine_id=machine_id, payload=payload)
            timer.mark("precheck_epoch")
            # Parsing runs in this lane's worker process, off serve's GIL.
            spec, parsed = await raw_workers.parse_envelope(
                payload,
                tenant_id=tenant_id,
                machine_id=machine_id,
                lane=lane,
            )
            timer.mark("parse")
            shape_canary.record(spec.provider, str(spec.session_id), parsed.get("shape_canary"))
        catalogd = get_catalogd_client()
        if catalogd is None:
            raise CatalogUnavailable("catalogd is not supervised")
        if epoch_is_new or _continues_last_commit(catalogd, str(spec.source_epoch), spec.range_start):
            # Provably not committed before (see _ingest_epochs): skip the read.
            objects = [{"receipt": None}]
        else:
            existing = await catalogd.call(
                "storage.raw_object.exists.batch.v2",
                {"envelope_ids": [parsed["expected_envelope_id"]]},
            )
            objects = existing.get("objects")
        timer.mark("exists_check")
        if not isinstance(objects, list) or len(objects) != 1 or not isinstance(objects[0], dict):
            raise CatalogUnavailable("catalog returned an invalid raw-object existence result")
        if objects[0].get("receipt") is not None:
            try:
                stored_object_hash = lower_hash(objects[0]["object_hash"], "object_hash")
            except (KeyError, TypeError, ValueError) as exc:
                raise CatalogUnavailable("catalog returned an invalid raw-object existence result") from exc
            replay_receipt = _validated_receipt(
                objects[0]["receipt"],
                expected_envelope_id=parsed["expected_envelope_id"],
                expected_object_hash=stored_object_hash,
            )
            # Known, but not where this process's commits end: a run of
            # resent envelopes keeps being answered by this read.
            _remember_source_epoch(catalogd, str(spec.source_epoch))
            if parsed["provider_facts"]:
                # The bytes are already durable; facts a pre-facts engine never
                # shipped (or a backfill re-sends) still need their rows, and
                # a provider title among them still names the session.
                replay_facts_result = await catalogd.call(
                    "session.provider_facts.insert.v2",
                    {
                        "session_id": str(spec.session_id),
                        "source_epoch": str(spec.source_epoch),
                        "provider_facts": parsed["provider_facts"],
                    },
                    timeout_seconds=_STORAGE_COMMIT_CATALOG_TIMEOUT_SECONDS,
                )
                if (
                    int((replay_facts_result or {}).get("delegation_reconciled") or 0) > 0
                    or int((replay_facts_result or {}).get("inserted") or 0) > 0
                ):
                    _publish_storage_ingest_wake(
                        session_id=str(spec.session_id),
                        provider=spec.provider,
                        events_inserted=0,
                    )
                    enqueue_transcripts(
                        lambda: _ingest_transcript_places(spec.session_id, {}, None, parsed["provider_facts"]), hook="ingest_replay"
                    )
                replayed_title = _select_provider_title(parsed["provider_facts"])
                if replayed_title is not None:
                    await _apply_provider_title(
                        catalogd,
                        spec.session_id,
                        replayed_title[0],
                        source=replayed_title[1],
                    )
            return replay_receipt

        owner_value = getattr(auth_token, "owner_id", None)
        # Host authority (host-normalized-transcripts Phase 4): the host names
        # the generation and, for a witnessed envelope, builds the render.
        from zerg.services.host_render import HostRenderUnavailable
        from zerg.services.host_render import render_at_ingest

        try:
            host_render = await render_at_ingest(
                catalog=catalogd,
                raw_workers=raw_workers,
                raw_spec=spec,
                parsed=parsed,
                owner_id=str(owner_value) if owner_value is not None else None,
                lane=lane,
            )
        except HostRenderUnavailable as exc:
            raise _http_error(
                status.HTTP_503_SERVICE_UNAVAILABLE, "storage_lane_busy", "The host normalizer is busy; retry this envelope."
            ) from exc
        if host_render is not None:
            parsed["render_spec"] = host_render["spec"]
        timer.mark("host_render")
        render_spec = parsed["render_spec"]
        if render_spec is not None and (host_render is None or host_render["render_source"] == "laptop"):
            parsed["render_spec"] = await enrich_render_interaction_kinds(
                catalog=catalogd,
                raw_workers=raw_workers,
                session_id=str(spec.session_id),
                owner_id=str(owner_value) if owner_value is not None else None,
                raw_spec=spec,
                render_spec=render_spec,
                manifest_cache={},
                lane=lane,
            )
        timer.mark("enrich_render")

        # Admission guards the shared archive filesystem every tenant writes
        # to, so it runs for both lanes: a client that labels its own traffic
        # `live` must not be able to keep storing bytes past the disk floor.
        await _admit_historical_storage(
            admitted_bytes=sum(len(record.data) for record in spec.records),
            path="storage_v2",
            lane=lane,
            import_history=_is_history_import(request, lane),
        )
        timer.mark("storage_admission")

        async with raw_workers.admission(lane):
            timer.mark("seal_admission_wait")
            raw_task = asyncio.create_task(raw_workers.seal(spec, lane=parsed["lane"]))
            render_spec = parsed["render_spec"]
            render_task = asyncio.create_task(render_workers.seal(render_spec, lane=parsed["lane"])) if render_spec is not None else None
            try:
                sealed = await raw_task
            except BaseException:
                if render_task is not None:
                    await asyncio.gather(render_task, return_exceptions=True)
                raise
            if sealed.envelope_id != parsed["expected_envelope_id"]:
                raise RawObjectWorkerError("sealed raw object identity changed after admission")
            if render_task is not None:
                # A failed render seal must fail the whole commit. Committing
                # the raw object alone would hand the engine a durable receipt
                # for events that reach no timeline, detail, search or
                # embedding read — renders are per-batch deltas, no later
                # envelope backfills them, and a re-send short-circuits on
                # dedup. Failing here keeps the raw bytes uncommitted so the
                # engine retries the same envelope.
                sealed_render = await render_task
        timer.mark("seal")
        render_manifest = None
        if sealed_render is not None and render_spec is not None:
            from zerg.services.host_render import render_manifest as _render_manifest

            render_manifest = _render_manifest(render_spec, sealed_render)
            if host_render is not None:
                render_manifest.update(
                    render_source=host_render["render_source"],
                    object_parser_revision=host_render["object_parser_revision"],
                    host_generation=True,
                )
        # Provenance for sends: the user events in this batch are the only
        # chance to say which Longhouse receipt each one became. The commit
        # links them in its own transaction (best effort, as before).
        input_link_candidates = user_input_candidates(list(render_spec.records)) if render_manifest is not None else []
        committed = await catalogd.call(
            "storage.raw_object.commit.v2",
            {
                "protocol_version": 2,
                # A machine's backfill yields to live commits in the catalog writer.
                "ingest_lane": lane,
                "tenant_id": tenant_id,
                "owner_id": str(owner_value) if owner_value is not None else None,
                "session_id": str(spec.session_id),
                "machine_id": machine_id,
                "provider": spec.provider,
                "opaque_source_id": spec.opaque_source_id,
                "source_epoch": str(spec.source_epoch),
                "predecessor_source_epoch": (
                    str(parsed["predecessor_source_epoch"]) if parsed["predecessor_source_epoch"] is not None else None
                ),
                "epoch_opened_at": parsed["opened_at"].isoformat(),
                "range_kind": spec.range_kind,
                "range_start": spec.range_start,
                "range_end": spec.range_end,
                "record_hashes": list(sealed.record_hashes),
                "envelope_id": sealed.envelope_id,
                "object_hash": sealed.object_hash,
                "payload_hash": sealed.payload_hash,
                "compressed_hash": sealed.compressed_hash,
                "object_path": sealed.object_path,
                "uncompressed_size": sealed.uncompressed_size,
                "compressed_size": sealed.compressed_size,
                "provenance_kind": spec.provenance_kind,
                "render_state": "ready" if render_manifest is not None else "pending",
                "media_refs": parsed["media_refs"],
                # Register every projector that can do work for this provider.
                # Search and dense embeddings consume every render; semantic-v2
                # is Claude-only sequence repair and must not acquire a global
                # no-op backlog that delays real Claude debt.
                "projectors": list(storage_projectors_for_provider(spec.provider)) if render_manifest is not None else ["render-v2"],
                "render_manifest": render_manifest,
                "session_facts": parsed["session_facts"],
                "conversation_resets": _conversation_resets(render_spec),
                "provider_facts": parsed["provider_facts"],
                "sealed_at": datetime.now(UTC).isoformat(),
                **({"input_link_candidates": input_link_candidates} if input_link_candidates else {}),
            },
            timeout_seconds=_STORAGE_COMMIT_CATALOG_TIMEOUT_SECONDS,
        )
        timer.mark("catalog_commit")
        if host_render is not None and (
            (render_manifest is not None and committed.get("render_served") is False)
            or (render_manifest is None and host_render.get("witnessed"))
        ):
            # A host generation that does not cover what is served yet, or a
            # witnessed envelope ingest could not render alone: fill it now.
            from zerg.services.host_render import schedule_host_rebuild

            schedule_host_rebuild(str(spec.session_id))
        committed_receipt = _validated_receipt(
            committed.get("receipt"),
            expected_envelope_id=sealed.envelope_id,
            expected_object_hash=sealed.object_hash,
        )
        _remember_source_epoch(
            catalogd,
            str(spec.source_epoch),
            committed_end=spec.range_end if committed.get("created") is True else None,
        )
        provider_title = _select_provider_title(parsed["provider_facts"])
        if provider_title is not None:
            await _apply_provider_title(
                catalogd,
                spec.session_id,
                provider_title[0],
                source=provider_title[1],
            )
            timer.mark("provider_title")
        if (
            committed.get("title_generation_required") is True
            and render_manifest is not None
            and str(render_manifest.get("first_user_message_preview") or "").strip()
        ):
            from zerg.services.storage_session_titles import schedule_storage_session_title

            schedule_storage_session_title(
                {
                    "session_id": str(spec.session_id),
                    "first_user_message": render_manifest.get("first_user_message_title_source")
                    or render_manifest["first_user_message_preview"],
                    "provider": spec.provider,
                    "project": parsed["session_facts"].get("project"),
                    "git_branch": parsed["session_facts"].get("git_branch"),
                    "canonical_title_eligible": True,
                }
            )
        # Wake clients whenever the commit changed what the read paths serve,
        # not when a message counter moved. An envelope of only system rows or
        # only excluded local-control rows still advances the session, and a
        # raw-only envelope still moves its session facts; gating on
        # user/assistant/tool counts left those changes invisible until some
        # unrelated commit happened to wake the page. An exact replay changes
        # nothing, so it stays silent.
        if committed.get("created") is True:
            committed_bytes = int(sealed.compressed_size) + (int(sealed_render.compressed_size) if sealed_render is not None else 0)
            _record_committed_storage_bytes(committed_bytes, source_bytes=int(sealed.uncompressed_size))
            from zerg.services.io_ledger import record_ingest

            record_ingest(
                source_bytes=int(sealed.uncompressed_size),
                stored_bytes=committed_bytes,
                wire_bytes=_declared_body_bytes(request),
            )
            parent_session_id = committed.get("delegation_parent_session_id")
            trace = None
            if ship_trace is not None and lane == "live" and received_at is not None:
                trace = observe_ingest(
                    ship_trace,
                    received_at=received_at,
                    stages_ms={**timer.stages_ms(), "before_handler": max(0.0, (timer.started - received_at) * 1000.0)},
                    newest_row_at_ms=newest_row_ms(render_spec.records) if render_spec is not None else None,
                    host_rendered=host_render is not None,
                    session_id=str(spec.session_id),
                )
            _publish_storage_ingest_wake(
                session_id=str(spec.session_id),
                provider=spec.provider,
                events_inserted=int(render_manifest["event_count"] or 0) if render_manifest is not None else 0,
                parent_session_id=parent_session_id if isinstance(parent_session_id, str) and parent_session_id else None,
                trace=trace,
                commit_fields=_wake_commit_fields(
                    committed,
                    session_id=spec.session_id,
                    owner_id=owner_value,
                    provider=spec.provider,
                    lane=lane,
                    render_spec=render_spec if render_manifest is not None else None,
                    media_refs=parsed["media_refs"],
                ),
            )
            enqueue_transcripts(
                lambda: _ingest_transcript_places(spec.session_id, committed, render_manifest, parsed["provider_facts"], parent_session_id),
                hook="ingest",
            )
        timer.log_if_slow(lane)
        return committed_receipt
    except CatalogRemoteError as exc:
        if exc.code == "session_deleted" and sealed is not None:
            await _dispose_rejected_sealed_objects(
                catalogd,
                tenant_id=tenant_id,
                session_id=spec.session_id,
                raw_workers=raw_workers,
                render_workers=render_workers,
                sealed=sealed,
                sealed_render=sealed_render,
            )
        _raise_catalog_error(exc)
    except CatalogUnavailable as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Storage-v2 catalog is temporarily unavailable.",
        ) from exc
    except RawObjectWorkerBusy as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "storage_lane_busy",
            "Storage-v2 worker lane is full; retry the same envelope.",
            headers={
                "X-Longhouse-Storage-Backpressure": "storage_lane_busy",
                "X-Longhouse-Storage-Lane": lane,
                "Retry-After": "5",
            },
        ) from exc
    except RenderObjectWorkerBusy as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "storage_lane_busy",
            "Storage-v2 render lane is full; retry the same envelope.",
            headers={
                "X-Longhouse-Storage-Backpressure": "storage_lane_busy",
                "X-Longhouse-Storage-Lane": lane,
                "Retry-After": "5",
            },
        ) from exc
    except RawObjectValidationError as exc:
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_envelope", str(exc)) from exc
    except StorageV2SemanticRecoveryPermanentError as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "semantic_recovery_permanent",
            "Provider interaction evidence exceeds the safe replay bound; manual repair is required.",
        ) from exc
    except StorageV2SemanticRecoveryError as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "semantic_recovery_pending",
            "Provider interaction semantics are pending immutable raw history; retry the envelope.",
            headers={"Retry-After": "60"},
        ) from exc
    except RawObjectWorkerError as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "storage_worker_unavailable",
            "Storage-v2 worker failed; retry the same envelope.",
        ) from exc
    except RenderObjectValidationError as exc:
        # The envelope itself is unacceptable -- the 4 MiB render bound is
        # reachable in normal operation, because the engine ships 4 MiB raw
        # batches and the render re-serialization is larger. Retrying identical
        # bytes can never succeed, so answer 422 like the raw-side bound above:
        # the engine quarantines a 422 visibly and `longhouse shipping discard`
        # clears it, where a 503 would spin forever.
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_envelope", str(exc)) from exc
    except RenderObjectWorkerError as exc:
        # The worker failed, not the envelope. Retrying the same bytes is the
        # right move -- but never commit an envelope whose events nothing will
        # ever serve.
        logger.warning(
            "Storage-v2 render seal failed; envelope rejected",
            extra={"lane": lane, "error": str(exc)},
        )
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "storage_worker_unavailable",
            "Storage-v2 render worker failed; retry the same envelope.",
        ) from exc
    except PermissionError as exc:
        raise _http_error(status.HTTP_403_FORBIDDEN, "identity_mismatch", str(exc)) from exc
    except ValueError as exc:
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_envelope", str(exc)) from exc


def _time_edge_order_key(order_time_us: int, *, anchor: str) -> tuple[int, str, str, str, str, int, int]:
    """An order key just outside every row at ``order_time_us``: before them for a start read, after them for a tail read.

    Every row has a non-empty machine id, so ``(t, "", ...)`` sorts before all
    rows at time t and ``(t + 1, "", ...)`` after them.
    """
    return (order_time_us if anchor == "start" else order_time_us + 1, "", "", "", "", 0, 0)


def _cursor_order_key(cursor: RenderDetailCursor) -> tuple[int, str, str, str, str, int, int]:
    return (
        cursor.order_time_us,
        cursor.machine_id,
        cursor.provider,
        cursor.opaque_source_id,
        str(cursor.source_epoch),
        cursor.source_position,
        cursor.event_subordinal,
    )


def _render_record_order_key(decoded, record: RenderRecord) -> tuple[int, str, str, str, str, int, int]:
    spec = decoded.spec
    return (
        record.order_time_us,
        spec.machine_id,
        spec.provider,
        spec.opaque_source_id,
        str(spec.source_epoch),
        record.source_position,
        record.event_subordinal,
    )


def _manifest_event_count(item: object) -> int:
    """Events a manifest descriptor says its object holds; unknown counts as many."""
    count = item.get("event_count") if isinstance(item, dict) else None
    return count if type(count) is int and count >= 0 else _RENDER_READ_AHEAD_MAX_OBJECTS * 1_000


def _render_manifest_first_page(*, anchor: str, limit: int) -> int:
    """How many object descriptors the first manifest call asks for.

    A tail read usually stops within a few objects, and the catalog serves a
    tail page in index order, so growing pages cost little. A start-anchored
    read pages forward through history (the external poller: 200 events per
    page from the start), and the catalog sorts every object after the cursor
    on each call, so one call sized to the page replaces three. Every object
    holds at least one event and a page stops once it holds ``limit + 1``, so
    ``limit + 2`` descriptors cover a page whose objects each show an event,
    plus the next descriptor the stop rule reads.
    """

    if anchor != "start":
        return _RENDER_MANIFEST_FIRST_PAGE
    return min(max(_RENDER_MANIFEST_FIRST_PAGE, limit + 2), _RENDER_MANIFEST_LIMIT)


def _claude_abandoned_event_ids(
    records: list[tuple[tuple[int, str, str, str, str, int, int], RenderRecord]],
) -> set[str]:
    return superseded_user_event_ids((key, record.event_id, record.parent_uuid) for key, record in records if record.role == "user")


def _manifest_first_key(manifest: dict[str, object]) -> tuple[int, str, str, str, str, int, int]:
    raw = manifest.get("first_order_key")
    if not isinstance(raw, str):
        raise ValueError("render manifest is missing its first order key")
    decoded = json.loads(raw)
    if not isinstance(decoded, list) or len(decoded) != 7:
        raise ValueError("render manifest first order key is invalid")
    return tuple(decoded)  # type: ignore[return-value]


def _manifest_last_key(manifest: dict[str, object]) -> tuple[int, str, str, str, str, int, int]:
    raw = manifest.get("last_order_key")
    if not isinstance(raw, str):
        raise ValueError("render manifest is missing its last order key")
    decoded = json.loads(raw)
    if not isinstance(decoded, list) or len(decoded) != 7:
        raise ValueError("render manifest last order key is invalid")
    return tuple(decoded)  # type: ignore[return-value]


def _render_event_wire(
    session_id: UUID,
    generation_id: UUID,
    decoded,
    record: RenderRecord,
    *,
    interaction_kind: str | None = None,
    primary: Source | None = None,
) -> dict[str, object]:
    """One render record as the reader serves it.

    ``event_id`` is the engine id the server joins facts, receipts and
    branches by; ``served_id`` is the id clients key the row by, which names
    the source for rows outside the session's primary one
    (``zerg.storage_v2.row_identity``). ``primary`` None serves engine ids.
    """
    spec = decoded.spec
    try:
        seconds, microseconds = divmod(record.order_time_us, 1_000_000)
        timestamp = datetime.fromtimestamp(seconds, tz=UTC).replace(microsecond=microseconds).isoformat()
    except (OverflowError, OSError, ValueError) as exc:
        raise ValueError("render event timestamp is outside the supported range") from exc
    cursor = RenderDetailCursor(
        session_id=session_id,
        render_generation=generation_id,
        order_time_us=record.order_time_us,
        machine_id=spec.machine_id,
        provider=spec.provider,
        opaque_source_id=spec.opaque_source_id,
        source_epoch=spec.source_epoch,
        source_position=record.source_position,
        event_subordinal=record.event_subordinal,
        event_tag=render_event_tag(record.event_id),
    )
    effective_interaction_kind = interaction_kind or record.interaction_kind
    role = record.role
    content_text = record.content_text
    if effective_interaction_kind == INTERACTION_PROVIDER_NOTIFICATION:
        role = "system"
        content_text = provider_notification_display_text(spec.provider, content_text) or content_text
    return {
        "event_id": record.event_id,
        "served_id": served_row_id(record.event_id, machine_id=spec.machine_id, opaque_source_id=spec.opaque_source_id, primary=primary),
        "cursor": render_detail_cursor_token(cursor),
        "timestamp": timestamp,
        "role": role,
        "content_text": content_text,
        "interaction_kind": effective_interaction_kind,
        "item": record.item,
        "tool_name": record.tool_name,
        "tool_input_json": record.tool_input_json,
        "tool_output_text": record.tool_output_text,
        "tool_call_id": record.tool_call_id,
        "thread_id": record.thread_id,
        "branch_kind": record.branch_kind,
        "raw_locator": {
            "source_envelope_id": spec.source_envelope_id,
            "raw_record_ordinal": record.raw_record_ordinal,
            # Media references are stamped with the same provider source
            # position as the event parsed from that line, so the workspace needs
            # both coordinates here to place an image on the row that owns it.
            "source_position": record.source_position,
            "event_subordinal": record.event_subordinal,
        },
    }


@router.get("/sessions")
async def list_storage_v2_sessions(
    before_last_activity_at: datetime | None = Query(None),
    before_session_id: UUID | None = Query(None),
    project: str | None = Query(None, min_length=1, max_length=255),
    provider: str | None = Query(None, min_length=1, max_length=32),
    include_test: bool = Query(False),
    limit: int = Query(50, ge=1, le=100),
    _auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    if (before_last_activity_at is None) != (before_session_id is None):
        raise _http_error(
            status.HTTP_422_UNPROCESSABLE_ENTITY,
            "invalid_cursor",
            "Timeline cursor fields must both be omitted or both be supplied.",
        )
    if before_last_activity_at is not None and before_last_activity_at.utcoffset() is None:
        raise _http_error(
            status.HTTP_422_UNPROCESSABLE_ENTITY,
            "invalid_cursor",
            "Timeline cursor timestamp must include a UTC offset.",
        )
    owner_value = owner_id_from_caller(_auth)
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        )
    try:
        result = await catalogd.call(
            "storage.session.timeline.list.v2",
            {
                "owner_id": str(owner_value),
                "before_last_activity_at": (
                    before_last_activity_at.astimezone(UTC).isoformat() if before_last_activity_at is not None else None
                ),
                "before_session_id": str(before_session_id) if before_session_id is not None else None,
                "project": project,
                "provider": provider,
                "include_test": include_test,
                "limit": limit,
            },
        )
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        ) from exc
    sessions = result.get("sessions")
    if not isinstance(sessions, list):
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_response_invalid",
            "The session catalog returned an invalid timeline page.",
        )
    next_cursor = None
    if result.get("has_more") is True and sessions:
        last = sessions[-1]
        if not isinstance(last, dict):
            raise _http_error(
                status.HTTP_503_SERVICE_UNAVAILABLE,
                "catalog_response_invalid",
                "The session catalog returned an invalid timeline row.",
            )
        next_cursor = {
            "before_last_activity_at": last.get("last_activity_at"),
            "before_session_id": last.get("session_id"),
        }
    return {
        "v": 2,
        "sessions": sessions,
        "next_cursor": next_cursor,
        "has_more": result.get("has_more") is True,
        "commit_seq": result.get("commit_seq"),
        "observed_at": result.get("observed_at"),
    }


@router.get("/sessions/{session_id}/raw")
async def read_storage_v2_session_raw(
    session_id: UUID,
    response: Response,
    cursor: str | None = Query(None, description="Exclusive source-ordered raw-object cursor"),
    max_objects: int = Query(1, ge=1, le=64, description="Maximum raw objects to batch per export page"),
    _auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    timing = ServerTimingRecorder(surface="raw_export")
    owner_value = owner_id_from_caller(_auth)
    after = None
    if cursor is not None:
        try:
            after = decode_raw_export_cursor_token(cursor)
        except ValueError as exc:
            raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_cursor", str(exc)) from exc
        if after.session_id != session_id:
            raise _http_error(
                status.HTTP_422_UNPROCESSABLE_ENTITY,
                "invalid_cursor",
                "Raw cursor belongs to a different session.",
            )
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        )
    after_source_key = None
    if after is not None:
        after_source_key = json.dumps(
            [
                after.machine_id,
                after.provider,
                after.opaque_source_id,
                str(after.source_epoch),
                f"{after.range_start:020d}",
                after.envelope_id,
            ],
            separators=(",", ":"),
        )
    try:
        with timing.span("raw_manifest"):
            manifest = await catalogd.call(
                "storage.session.raw_manifest.v2",
                {
                    "session_id": str(session_id),
                    "owner_id": str(owner_value),
                    "after_source_key": after_source_key,
                    "limit": max_objects,
                },
            )
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        ) from exc
    if manifest.get("deleted") is True or manifest.get("found") is not True:
        raise _http_error(status.HTTP_404_NOT_FOUND, "session_not_found", "Session was not found.")
    objects = manifest.get("objects")
    if not isinstance(objects, list):
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "raw_manifest_invalid",
            "The catalog returned an invalid raw manifest.",
        )
    if not objects:
        from zerg.metrics import product_read_bytes
        from zerg.metrics import product_read_objects

        product_read_objects.labels("raw_export", "raw").observe(0)
        product_read_bytes.labels("raw_export", "raw").observe(0)
        result = {
            "v": 2,
            "session_id": str(session_id),
            "object": None,
            "objects": [],
            "records": [],
            "next_cursor": None,
            "has_more": False,
        }
        timing.apply(response)
        return result

    page_max_bytes = 4 * 1024 * 1024
    workers = get_raw_object_worker_pool()
    object_metas: list[dict[str, object]] = []
    exported_records: list[dict[str, object]] = []
    last_cursor: RawExportCursor | None = None
    total_compressed_bytes = 0
    total_record_bytes = 0
    consumed = 0
    try:
        with timing.span("raw_object_read"):
            for item in objects:
                if not isinstance(item, dict):
                    raise _http_error(
                        status.HTTP_503_SERVICE_UNAVAILABLE,
                        "raw_manifest_invalid",
                        "The catalog returned an invalid raw-object row.",
                    )
                decoded = await workers.read(str(item["object_path"]), str(item["object_hash"]), str(item["tenant_id"]))
                spec = decoded.spec
                if (
                    spec.session_id != session_id
                    or decoded.envelope_id != item.get("envelope_id")
                    or decoded.object_hash != item.get("object_hash")
                ):
                    raise ValueError("raw object does not match its catalog manifest")
                item_bytes = sum(len(record.data) for record in spec.records)
                if consumed > 0 and total_record_bytes + item_bytes > page_max_bytes:
                    break
                object_metas.append(
                    {
                        "envelope_id": decoded.envelope_id,
                        "machine_id": spec.machine_id,
                        "provider": spec.provider,
                        "opaque_source_id": spec.opaque_source_id,
                        "source_epoch": str(spec.source_epoch),
                        "range_kind": spec.range_kind,
                        "range_start": spec.range_start,
                        "range_end": spec.range_end,
                        "provenance_kind": spec.provenance_kind,
                    }
                )
                for record in spec.records:
                    exported_records.append(
                        {"source_position": record.source_position, "data_b64": base64.b64encode(record.data).decode("ascii")}
                    )
                last_cursor = RawExportCursor(
                    session_id=session_id,
                    machine_id=spec.machine_id,
                    provider=spec.provider,
                    opaque_source_id=spec.opaque_source_id,
                    source_epoch=spec.source_epoch,
                    range_start=spec.range_start,
                    envelope_id=decoded.envelope_id,
                )
                total_compressed_bytes += int(item.get("compressed_size") or 0)
                total_record_bytes += item_bytes
                consumed += 1
                if total_record_bytes >= page_max_bytes:
                    break
    except (KeyError, TypeError, ValueError, RawObjectCorruptError, RawObjectWorkerError) as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "raw_read_failed",
            "The immutable raw object could not be verified.",
        ) from exc
    has_more = (consumed < len(objects)) or (manifest.get("objects_truncated") is True)
    from zerg.metrics import product_read_bytes
    from zerg.metrics import product_read_objects

    product_read_objects.labels("raw_export", "raw").observe(consumed)
    product_read_bytes.labels("raw_export", "raw").observe(total_compressed_bytes)
    result = {
        "v": 2,
        "session_id": str(session_id),
        "object": object_metas[0] if object_metas else None,
        "objects": object_metas,
        "records": exported_records,
        "next_cursor": raw_export_cursor_token(last_cursor) if (has_more and last_cursor is not None) else None,
        "has_more": has_more,
    }
    timing.apply(response)
    return result


@router.put("/sessions/{session_id}/native-state")
async def put_storage_v2_session_native_state(
    session_id: UUID,
    request: Request,
    _auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    """Store a compressed native-state snapshot for cross-device continuation."""

    from zerg.services.continuation_native_state import NativeStateTooLargeError
    from zerg.services.continuation_native_state import NativeStateValidationError
    from zerg.services.continuation_native_state import store_native_state_stream

    owner_value = owner_id_from_caller(_auth)
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        )
    try:
        manifest = await catalogd.call(
            "storage.session.raw_manifest.v2",
            {
                "session_id": str(session_id),
                "owner_id": str(owner_value),
                "after_source_key": None,
                "limit": 1,
            },
        )
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        ) from exc
    if manifest.get("deleted") is True or manifest.get("found") is not True:
        raise _http_error(status.HTTP_404_NOT_FOUND, "session_not_found", "Session was not found.")

    provider = str(request.headers.get("X-Longhouse-Provider") or "").strip().lower()
    provider_thread_id = str(request.headers.get("X-Longhouse-Provider-Thread-Id") or "").strip()
    expected_sha256 = str(request.headers.get("X-Longhouse-State-Sha256") or "").strip().lower()
    origin_device_id = getattr(_auth, "device_id", None)
    await admit_storage_write(admitted_bytes=_declared_body_bytes(request), path="native_state", lane="live")
    try:
        meta = await store_native_state_stream(
            owner_id=int(owner_value),
            session_id=session_id,
            provider=provider,
            provider_thread_id=provider_thread_id,
            expected_sha256=expected_sha256,
            chunks=request.stream(),
            origin_device_id=origin_device_id,
        )
    except NativeStateTooLargeError as exc:
        raise _http_error(status.HTTP_413_REQUEST_ENTITY_TOO_LARGE, "native_state_too_large", str(exc)) from exc
    except NativeStateValidationError as exc:
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_native_state", str(exc)) from exc
    return meta


@router.get("/sessions/{session_id}/native-state")
async def get_storage_v2_session_native_state(
    session_id: UUID,
    provider: str = Query("antigravity", description="Provider whose cached native state to download"),
    _auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> Response:
    """Download a cached compressed native-state snapshot for cross-device fork."""

    from fastapi.responses import FileResponse

    from zerg.services.continuation_native_state import read_native_state_snapshot

    owner_value = owner_id_from_caller(_auth)
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        )
    try:
        manifest = await catalogd.call(
            "storage.session.raw_manifest.v2",
            {
                "session_id": str(session_id),
                "owner_id": str(owner_value),
                "after_source_key": None,
                "limit": 1,
            },
        )
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        ) from exc
    if manifest.get("deleted") is True or manifest.get("found") is not True:
        raise _http_error(status.HTTP_404_NOT_FOUND, "session_not_found", "Session was not found.")

    found = read_native_state_snapshot(owner_id=int(owner_value), session_id=session_id, provider=provider)
    if found is None:
        raise _http_error(
            status.HTTP_404_NOT_FOUND,
            "native_state_not_found",
            "No native state snapshot is available for this session.",
        )
    blob_path, meta = found
    headers = {
        "X-Longhouse-Provider": str(meta.get("provider") or provider),
        "X-Longhouse-Provider-Thread-Id": str(meta.get("provider_thread_id") or ""),
        "X-Longhouse-State-Sha256": str(meta.get("sha256") or ""),
    }
    return FileResponse(path=blob_path, media_type="application/zstd", headers=headers)


def _session_detail_read_lock(session_id: UUID) -> asyncio.Lock:
    """Return one process-local user-read lane for a session.

    Creating the lock contains no await, so lookup/install is atomic on the
    Runtime Host event loop.  Weak storage drops idle session identities while
    active and waiting tasks retain the lock they use.
    """

    key = str(session_id)
    lock = _SESSION_DETAIL_READ_LOCKS.get(key)
    if lock is None:
        lock = asyncio.Lock()
        _SESSION_DETAIL_READ_LOCKS[key] = lock
    return lock


def _same_place(event: dict[str, object], cursor: RenderDetailCursor) -> bool:
    """Whether a served event is the row the cursor names: same order key and, for a tagged cursor, same id."""
    try:
        served = decode_render_detail_cursor_token(str(event.get("cursor")))
    except ValueError:
        return False
    if _cursor_order_key(served) != _cursor_order_key(cursor):
        return False
    return cursor.event_tag is None or render_event_tag(str(event.get("event_id"))) == cursor.event_tag


async def _row_at(
    cursor: RenderDetailCursor,
    *,
    session_id: UUID,
    owner_id: str,
    timing: ServerTimingRecorder,
    lane: str = "user",
) -> dict[str, Any] | None:
    """The row at exactly the cursor's place in the cursor's generation, or None (another row, or none, stands there)."""
    if cursor.event_subordinal >= (1 << 32) - 1:
        return None
    # The newest row before the next subordinal is the row at this place, if any.
    bound = replace(cursor, event_subordinal=cursor.event_subordinal + 1, event_tag=None)
    page = await _read_storage_v2_session_events_page_admitted(
        session_id=session_id,
        owner_id=owner_id,
        cursor=render_detail_cursor_token(bound),
        anchor="tail",
        limit=1,
        branch_mode="all",
        timing=timing,
        lane=lane,
    )
    events = page.get("events")
    event = events[-1] if isinstance(events, list) and events else None
    return event if isinstance(event, dict) and _same_place(event, cursor) else None


async def _row_in_generation(
    cursor: RenderDetailCursor | None,
    generation_id: object,
    *,
    session_id: UUID,
    owner_id: str,
    timing: ServerTimingRecorder,
    lane: str = "user",
) -> tuple[RenderDetailCursor, dict[str, Any]] | None:
    """A cursor from an older generation re-pointed at `generation_id`, and its row, when the row stands at the same place there.

    Only a tagged (version 2) cursor names its row. Anything else, a row that
    moved (Cursor's store render renumbers positions) or a generation that
    moved again meanwhile, is None and the reader answers 409 as before.
    """
    if cursor is None or cursor.event_tag is None or generation_id is None:
        return None
    try:
        here = replace(cursor, render_generation=UUID(str(generation_id)))
    except ValueError:
        return None
    if here.render_generation == cursor.render_generation:
        return None
    try:
        row = await _row_at(here, session_id=session_id, owner_id=owner_id, timing=timing, lane=lane)
    except HTTPException as exc:
        if exc.status_code == status.HTTP_409_CONFLICT:
            return None
        raise
    return (here, row) if row is not None else None


async def read_storage_v2_row_at_cursor(
    *,
    session_id: UUID,
    owner_id: str,
    cursor: RenderDetailCursor,
) -> dict[str, Any] | None:
    """The row a transcript cursor names, read from the current generation (event bodies)."""
    timing = ServerTimingRecorder()
    lock = _session_detail_read_lock(session_id)
    await lock.acquire()
    try:
        try:
            return await _row_at(cursor, session_id=session_id, owner_id=owner_id, timing=timing)
        except HTTPException as exc:
            details = exc.detail.get("details") if isinstance(exc.detail, dict) else None
            current = details.get("current_generation_id") if isinstance(details, dict) else None
            if exc.status_code != status.HTTP_409_CONFLICT:
                raise
            moved = await _row_in_generation(cursor, current, session_id=session_id, owner_id=owner_id, timing=timing)
            return moved[1] if moved is not None else None
    finally:
        lock.release()


async def read_storage_v2_session_events_page(
    *,
    session_id: UUID,
    owner_id: str,
    cursor: str | None,
    anchor: str,
    limit: int,
    branch_mode: str = "all",
    timing: ServerTimingRecorder | None = None,
    lane: str = "user",
) -> dict[str, object]:
    """Serialize immutable object reads for one session within this host.

    ``lane="background"`` is a read no person waits on (the transcript
    materializer): it skips the per-session user read lock, decodes on the
    render pool's background lane, and leaves the shared decoded-object cache
    as it found it (hits are used, misses are not stored).
    """

    if lane not in READ_LANES:
        raise ValueError(f"read lane must be one of {sorted(READ_LANES)}")
    timing = timing or ServerTimingRecorder()
    if lane == "background":
        return await _read_storage_v2_session_events_page_admitted(
            session_id=session_id,
            owner_id=owner_id,
            cursor=cursor,
            anchor=anchor,
            limit=limit,
            branch_mode=branch_mode,
            timing=timing,
            lane=lane,
        )
    lock = _session_detail_read_lock(session_id)
    admission_started_at = monotonic()
    await lock.acquire()
    timing.record("read_admission", (monotonic() - admission_started_at) * 1000.0)
    try:
        return await _read_storage_v2_session_events_page_admitted(
            session_id=session_id,
            owner_id=owner_id,
            cursor=cursor,
            anchor=anchor,
            limit=limit,
            branch_mode=branch_mode,
            timing=timing,
        )
    finally:
        lock.release()


async def _read_storage_v2_session_events_page_admitted(
    *,
    session_id: UUID,
    owner_id: str,
    cursor: str | None,
    anchor: str,
    limit: int,
    branch_mode: str = "all",
    timing: ServerTimingRecorder,
    lane: str = "user",
) -> dict[str, object]:
    """Read one verified render page for a known owner.

    Browser and machine routes share this physical read so the canonical
    product surfaces cannot drift back toward the cold monolith.
    """

    if anchor not in {"start", "tail"}:
        raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_anchor", "anchor must be start or tail")
    if branch_mode not in {"head", "all"}:
        raise _http_error(status.HTTP_400_BAD_REQUEST, "invalid_branch_mode", "branch_mode must be one of: head, all")
    decoded_cursor = None
    if cursor is not None:
        try:
            decoded_cursor = decode_render_detail_cursor_token(cursor)
        except ValueError as exc:
            raise _http_error(status.HTTP_422_UNPROCESSABLE_ENTITY, "invalid_cursor", str(exc)) from exc
        if decoded_cursor.session_id != session_id:
            raise _http_error(
                status.HTTP_422_UNPROCESSABLE_ENTITY,
                "invalid_cursor",
                "Render cursor belongs to a different session.",
            )

    catalogd = get_catalogd_client()
    if catalogd is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        )
    # The manifest window reaches every object holding a row at the cursor's
    # time: copies of one record share its time, and the read folds a copy
    # only when it holds the primary row too (zerg.storage_v2.row_identity).
    # Rows are still served strictly past the cursor.
    cursor_order_key = (
        json.dumps(_time_edge_order_key(decoded_cursor.order_time_us, anchor=anchor), separators=(",", ":"))
        if decoded_cursor is not None
        else None
    )
    retain_product_metrics = timing is not None and timing.product_surface is not None
    try:
        with timing.span("render_manifest"):
            manifest = await catalogd.call(
                "storage.session.render_manifest.v2",
                {
                    "session_id": str(session_id),
                    "owner_id": owner_id,
                    "generation_id": str(decoded_cursor.render_generation) if decoded_cursor is not None else None,
                    "anchor": anchor,
                    "after_order_key": cursor_order_key if anchor == "start" else None,
                    "before_order_key": cursor_order_key if anchor == "tail" else None,
                    "limit": _render_manifest_first_page(anchor=anchor, limit=limit),
                },
                timeout_seconds=_SESSION_DETAIL_CATALOG_TIMEOUT_SECONDS,
            )
    except (CatalogUnavailable, CatalogRemoteError) as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "The session catalog is temporarily unavailable.",
        ) from exc
    if manifest.get("deleted") is True or manifest.get("found") is not True:
        raise _http_error(status.HTTP_404_NOT_FOUND, "session_not_found", "Session was not found.")
    if manifest.get("stale_generation") is True:
        # A rebuild keeps row ids and, almost always, their order keys: read on
        # from where the cursor's row stands now, when it still stands there.
        moved = await _row_in_generation(
            decoded_cursor,
            manifest.get("current_generation_id"),
            session_id=session_id,
            owner_id=owner_id,
            timing=timing,
            lane=lane,
        )
        if moved is not None:
            return await _read_storage_v2_session_events_page_admitted(
                session_id=session_id,
                owner_id=owner_id,
                cursor=render_detail_cursor_token(moved[0]),
                anchor=anchor,
                limit=limit,
                branch_mode=branch_mode,
                timing=timing,
                lane=lane,
            )
        raise _http_error(
            status.HTTP_409_CONFLICT,
            "stale_generation",
            "The render generation changed; restart pagination from the current generation.",
            details={"current_generation_id": manifest.get("current_generation_id")},
        )
    generation = manifest.get("generation")
    objects = manifest.get("objects")
    if manifest.get("current_generation_id") is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "render_not_ready",
            "Raw history is durable but its render generation is not ready.",
        )
    if not isinstance(generation, dict) or not isinstance(objects, list):
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "render_manifest_invalid",
            "The catalog returned an invalid render manifest.",
        )
    if manifest.get("abandoned_events") is None:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "branch_projection_pending",
            "Abandoned event counts require verified semantic repair of this render generation.",
            headers={"Retry-After": "60"},
        )
    primary = primary_source(generation.get("first_order_key"))
    try:
        generation_id = UUID(str(generation["generation_id"]))
        total = int(generation["event_count"])
        abandoned_events = int(manifest["abandoned_events"])
    except (KeyError, TypeError, ValueError) as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "render_manifest_invalid",
            "The catalog returned an invalid render generation.",
        ) from exc

    if abandoned_events < 0 or abandoned_events > total:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "render_manifest_invalid",
            "The catalog returned invalid abandoned event counts.",
        )
    objects_truncated = manifest.get("objects_truncated") is True

    async def fetch_more_objects() -> bool:
        """Append the next manifest page; False once the manifest is exhausted."""
        nonlocal objects_truncated
        if not objects_truncated or not objects or len(objects) >= _RENDER_MANIFEST_LIMIT:
            return False
        last = objects[-1]
        edge_key = _manifest_last_key(last) if anchor == "tail" else _manifest_first_key(last)
        started = monotonic()
        try:
            page = await catalogd.call(
                "storage.session.render_manifest.v2",
                {
                    "session_id": str(session_id),
                    "owner_id": owner_id,
                    "generation_id": str(generation_id),
                    "anchor": anchor,
                    "after_order_key": cursor_order_key if anchor == "start" else None,
                    "before_order_key": cursor_order_key if anchor == "tail" else None,
                    "limit": min(len(objects) * (_RENDER_MANIFEST_GROWTH - 1), _RENDER_MANIFEST_LIMIT - len(objects)),
                    "object_cursor": json.dumps([*edge_key, str(last["object_id"])], separators=(",", ":")),
                },
                timeout_seconds=_SESSION_DETAIL_CATALOG_TIMEOUT_SECONDS,
            )
        except (CatalogUnavailable, CatalogRemoteError) as exc:
            raise _http_error(
                status.HTTP_503_SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "The session catalog is temporarily unavailable.",
            ) from exc
        finally:
            timing.record("render_manifest_page", (monotonic() - started) * 1000.0)
        if page.get("deleted") is True or page.get("found") is not True:
            raise _http_error(status.HTTP_404_NOT_FOUND, "session_not_found", "Session was not found.")
        if page.get("stale_generation") is True:
            raise _http_error(
                status.HTTP_409_CONFLICT,
                "stale_generation",
                "The render generation changed; restart pagination from the current generation.",
                details={"current_generation_id": page.get("current_generation_id")},
            )
        more = page.get("objects")
        if not isinstance(more, list):
            raise ValueError("render manifest page is invalid")
        objects.extend(more)
        objects_truncated = page.get("objects_truncated") is True
        return bool(more)

    workers = get_render_object_worker_pool()
    read_ahead: dict[int, object] = {}
    read_ahead_end = 0
    read_ahead_size = _RENDER_READ_BATCH

    async def read_objects(start: int, count: int, *, events_wanted: int | None) -> list[object]:
        """Decoded objects ``[start, start + count)``, reading ahead in batches.

        ``events_wanted`` bounds the read-ahead by the manifest's event counts:
        once the objects from ``start`` hold that many events, reading further
        is a guess the page will likely not need. ``None`` reads ahead freely.
        """
        nonlocal read_ahead_end, read_ahead_size
        if start + count > read_ahead_end:
            first = max(start, read_ahead_end)
            covered = sum(_manifest_event_count(objects[index]) for index in range(start, first))
            stop = first
            budget = _RENDER_READ_AHEAD_MAX_BYTES
            limit_index = min(len(objects), max(start + count, first + read_ahead_size))
            while stop < limit_index:
                item = objects[stop]
                # Objects the page needs are always read; read-ahead stops at
                # a descriptor it cannot use, at the byte budget, or once the
                # objects already chosen hold the events the page still wants.
                if stop >= start + count and (
                    not isinstance(item, dict)
                    or "object_path" not in item
                    or "object_hash" not in item
                    or int(item.get("uncompressed_size") or 0) > budget
                    or (events_wanted is not None and covered >= events_wanted)
                ):
                    break
                if isinstance(item, dict):
                    budget -= int(item.get("uncompressed_size") or 0)
                covered += _manifest_event_count(item)
                stop += 1
            batch = objects[first:stop]
            # Sealed objects are immutable: decode only those this process has not.
            cache = getattr(workers, "decoded_cache", None)
            misses: list[int] = []
            for offset, item in enumerate(batch):
                cached = cache.get(str(item["object_path"]), str(item["object_hash"])) if cache is not None else None
                if cached is None:
                    misses.append(offset)
                else:
                    read_ahead[first + offset] = cached
            if misses:
                background = lane == "background"
                results = await workers.read_many(
                    [(str(batch[offset]["object_path"]), str(batch[offset]["object_hash"])) for offset in misses],
                    lane=lane,
                    queue_timeout_seconds=(
                        _BACKGROUND_READ_QUEUE_TIMEOUT_SECONDS if background else _SESSION_DETAIL_WORKER_QUEUE_TIMEOUT_SECONDS
                    ),
                    **({"operation_timeout_seconds": _BACKGROUND_READ_OPERATION_TIMEOUT_SECONDS} if background else {}),
                )
                for offset, result in zip(misses, results, strict=True):
                    read_ahead[first + offset] = result
                    # A background read does not fill the cache the pages people open share.
                    if cache is not None and not background and not isinstance(result, BaseException):
                        item = batch[offset]
                        cache.put(str(item["object_path"]), str(item["object_hash"]), result, int(item.get("uncompressed_size") or 0))
            read_ahead_end = stop
            read_ahead_size = min(read_ahead_size * 2, _RENDER_READ_AHEAD_MAX_OBJECTS)
        decoded = [read_ahead.pop(index) for index in range(start, start + count)]
        for result in decoded:
            if isinstance(result, BaseException):
                raise result
        return decoded

    ordered_events: list[tuple[tuple[int, str, str, str, str, int, int], dict[str, object]]] = []
    claude_generation = False
    claude_branch_records: list[tuple[tuple[int, str, str, str, str, int, int], RenderRecord]] = []
    claude_semantic_event_ids: set[str] = set()
    # Every record the read decodes, the page's or not: what a copy is recognised by.
    copies = ReadCopies(primary)
    next_object_index = 0
    cursor_key = _cursor_order_key(decoded_cursor) if decoded_cursor is not None else None
    object_read_duration_ms = 0.0
    try:
        while next_object_index < len(objects) or await fetch_more_objects():
            batch_manifests = objects[next_object_index : next_object_index + _RENDER_READ_BATCH]
            if any(not isinstance(item, dict) for item in batch_manifests):
                raise ValueError("render object manifest is invalid")
            object_read_started = monotonic()
            try:
                decoded_batch = await read_objects(
                    next_object_index,
                    len(batch_manifests),
                    # A start-anchored Claude page reads its whole manifest
                    # window (branch inference); every other page stops once
                    # it holds `limit` events past its cursor.
                    events_wanted=None if claude_generation and anchor == "start" else max(0, limit + 1 - len(ordered_events)),
                )
            finally:
                object_read_duration_ms += (monotonic() - object_read_started) * 1000.0
            for item, decoded in zip(batch_manifests, decoded_batch, strict=True):
                spec = decoded.spec
                claude_generation = claude_generation or infers_branches_from_parent_links(spec.provider)
                if (
                    spec.session_id != session_id
                    or spec.render_generation != generation_id
                    or spec.source_envelope_id != item.get("source_envelope_id")
                    or decoded.object_hash != item.get("object_hash")
                ):
                    raise ValueError("render object does not match its catalog manifest")
                for record in spec.records:
                    key = _render_record_order_key(decoded, record)
                    copies.see(machine_id=spec.machine_id, opaque_source_id=spec.opaque_source_id, event_id=record.event_id, key=key)
                    if claude_generation:
                        claude_branch_records.append((key, record))
                    # Reads never open raw: the object's stored kind is served
                    # as is. The semantic projector and `db semantic-backfill`
                    # raise older objects to the final version at write time.
                    interaction_kind = getattr(record, "interaction_kind", None)
                    is_timeline_surface_system = interaction_kind in {
                        INTERACTION_PROVIDER_NOTIFICATION,
                        INTERACTION_COMPACTION_BOUNDARY,
                    }
                    if not is_timeline_surface_system and not semantic_event_included(
                        spec.provider,
                        role=record.role,
                        content_text=record.content_text,
                        interaction_kind=interaction_kind,
                        # The session transcript is the surface that mirrors
                        # the terminal, so model reasoning belongs here while
                        # staying out of search, titles, and export.
                        include_reasoning=True,
                    ):
                        continue
                    if claude_generation:
                        claude_semantic_event_ids.add(record.event_id)
                    key = _render_record_order_key(decoded, record)
                    if branch_mode == "head" and record.branch_kind == "abandoned":
                        continue
                    if (anchor == "start" and (cursor_key is None or key > cursor_key)) or (
                        anchor == "tail" and (cursor_key is None or key < cursor_key)
                    ):
                        try:
                            wire = _render_event_wire(
                                session_id,
                                generation_id,
                                decoded,
                                record,
                                interaction_kind=interaction_kind,
                                primary=primary,
                            )
                        except ValueError:
                            # One unserializable row must not cost the reader
                            # the whole page. Sealing now rejects timestamps
                            # the read cannot express, so only pre-bound
                            # objects can land here and a parser-revision
                            # re-mint repairs them from durable raw.
                            logger.warning(
                                "storage-v2 render event skipped: unrepresentable timestamp "
                                "session_id=%s generation_id=%s event_id=%s order_time_us=%s",
                                session_id,
                                generation_id,
                                record.event_id,
                                record.order_time_us,
                            )
                            continue
                        ordered_events.append((key, wire))
            next_object_index += len(batch_manifests)
            ordered_events.sort(key=lambda item: item[0])
            if next_object_index >= len(objects):
                # The stop checks below read the next unread descriptor.
                await fetch_more_objects()
            # The page is counted without copies of primary rows: once the read
            # stops, every row of the boundary timestamps is in, so the fold
            # is exact for the rows the page serves.
            served_events = copies.fold(ordered_events)
            if claude_generation and anchor == "tail":
                visible_events = served_events
                if branch_mode == "head":
                    seen_abandoned_ids = _claude_abandoned_event_ids(claude_branch_records)
                    visible_events = [(key, wire) for key, wire in served_events if wire.get("event_id") not in seen_abandoned_ids]
                if len(visible_events) >= limit:
                    cutoff = visible_events[-limit][0]
                    # Whole timestamps: a copy and the row it copies share one.
                    if next_object_index >= len(objects) or _manifest_last_key(objects[next_object_index])[0] < cutoff[0]:
                        break
            elif not claude_generation and len(served_events) > limit:
                cutoff = served_events[limit][0] if anchor == "start" else served_events[-limit - 1][0]
                # Whole timestamps: a copy and the row it copies share one.
                if (
                    next_object_index >= len(objects)
                    or (anchor == "start" and _manifest_first_key(objects[next_object_index])[0] > cutoff[0])
                    or (anchor == "tail" and _manifest_last_key(objects[next_object_index])[0] < cutoff[0])
                ):
                    break
    except RenderObjectWorkerBusy as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "render_read_busy",
            "Session history is temporarily busy; retry shortly.",
            headers={"Retry-After": "1"},
        ) from exc
    except (
        KeyError,
        TypeError,
        ValueError,
        RenderObjectCorruptError,
        RenderObjectWorkerError,
    ) as exc:
        raise _http_error(
            status.HTTP_503_SERVICE_UNAVAILABLE,
            "render_read_failed",
            "The immutable render generation could not be verified.",
        ) from exc
    finally:
        timing.record("render_object_read", object_read_duration_ms)

    abandoned_ids = _claude_abandoned_event_ids(claude_branch_records) if claude_generation else set()
    # Catalog counts cover all explicit abandoned records in the generation,
    # including objects outside this page. Claude's legacy sibling inference
    # remains separate and must not double-count explicitly abandoned rows.
    explicit_abandoned_ids = {record.event_id for _, record in claude_branch_records if record.branch_kind == "abandoned"}
    abandoned_events += len((abandoned_ids & claude_semantic_event_ids) - explicit_abandoned_ids)
    for _, wire in ordered_events:
        if wire.get("event_id") in abandoned_ids:
            wire["branch_kind"] = "abandoned"
    if branch_mode == "head":
        ordered_events = [(key, wire) for key, wire in ordered_events if wire.get("event_id") not in abandoned_ids]
    # A provisional tool start gives way to its complete call row once both are in the read.
    superseded_starts = superseded_tool_start_ids(wire for _, wire in ordered_events)
    if superseded_starts:
        ordered_events = [(key, wire) for key, wire in ordered_events if wire.get("event_id") not in superseded_starts]
    ordered_events = name_repeats(copies.fold(ordered_events), session_id=session_id)

    page = ordered_events[:limit] if anchor == "start" else ordered_events[-limit:]
    has_more = len(ordered_events) > limit or next_object_index < len(objects) or objects_truncated
    logger.info(
        "storage-v2 session detail read session_id=%s generation_id=%s anchor=%s branch_mode=%s objects_read=%s events_kept=%s has_more=%s",
        session_id,
        generation_id,
        anchor,
        branch_mode,
        next_object_index,
        len(page),
        has_more,
    )
    if retain_product_metrics:
        from zerg.metrics import product_read_bytes
        from zerg.metrics import product_read_objects

        read_objects = objects[:next_object_index]
        compressed_bytes = sum(int(item.get("compressed_size") or 0) for item in read_objects if isinstance(item, dict))
        product_read_objects.labels("session_detail", "render").observe(next_object_index)
        product_read_bytes.labels("session_detail", "render").observe(compressed_bytes)
    return {
        "v": 2,
        "session_id": str(session_id),
        "generation_id": str(generation_id),
        "branch_mode": branch_mode,
        "events": [event for _, event in page],
        "next_cursor": (page[-1][1]["cursor"] if anchor == "start" else page[0][1]["cursor"]) if page and has_more else None,
        "has_more": has_more,
        "total": max(0, total - abandoned_events) if branch_mode == "head" else total,
        "abandoned_events": abandoned_events,
    }


@router.get("/sessions/{session_id}/events")
async def read_storage_v2_session_events(
    session_id: UUID,
    response: Response,
    cursor: str | None = Query(None, description="Exclusive generation-qualified render cursor"),
    anchor: str = Query("start", description="Page from the beginning or latest tail: start|tail"),
    limit: int = Query(100, ge=1, le=500),
    _auth: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    owner_value = owner_id_from_caller(_auth)
    timing = ServerTimingRecorder(surface="session_detail")
    result = await read_storage_v2_session_events_page(
        session_id=session_id,
        owner_id=str(owner_value),
        cursor=cursor,
        anchor=anchor,
        limit=limit,
        timing=timing,
    )
    timing.apply(response)
    return result


@router.post("/envelopes")
async def commit_storage_v2_envelope(
    request: Request,
    response: Response,
    auth_token: DeviceToken | object | None = Depends(verify_agents_caller),
    _single: None = Depends(require_single_tenant),
) -> dict[str, object]:
    received_at = request.scope.get(RECEIVED_AT_SCOPE_KEY)
    if not isinstance(received_at, float):
        received_at = monotonic()
    lane = request.headers.get("X-Longhouse-Storage-Lane", "").strip().lower()
    if lane not in {"live", "repair"}:
        raise _http_error(
            status.HTTP_422_UNPROCESSABLE_ENTITY,
            "invalid_lane",
            "X-Longhouse-Storage-Lane must be live or repair.",
        )
    receipt = await _commit_admitted_envelope(
        request,
        auth_token,
        lane=lane,
        raw_workers=get_raw_object_worker_pool(),
        render_workers=get_render_object_worker_pool(),
        ship_trace=parse_ship_trace(request.headers.get(SHIP_TRACE_HEADER)) if lane == "live" else None,
        received_at=received_at,
    )
    # The engine subtracts this from its round trip to get the network's share.
    response.headers[SERVER_MS_HEADER] = f"{(monotonic() - received_at) * 1000.0:.1f}"
    return receipt


__all__ = [
    "MAX_WIRE_BODY_BYTES",
    "commit_storage_v2_envelope",
    "read_storage_v2_row_at_cursor",
    "router",
    "storage_v2_capabilities",
]
