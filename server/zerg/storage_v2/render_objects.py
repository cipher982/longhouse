"""Deterministic immutable render objects for storage-v2 session detail."""

from __future__ import annotations

import hashlib
import json
import os
import re
import tempfile
from dataclasses import dataclass
from dataclasses import fields
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from uuid import UUID

import zstandard

from zerg.provider_contract.provider_interaction_semantics import INTERACTION_PROVIDER_NOTIFICATION
from zerg.provider_contract.provider_interaction_semantics import VALID_INTERACTION_KINDS
from zerg.provider_contract.provider_interaction_semantics import semantic_event_included
from zerg.storage_v2.packed import read_packed
from zerg.storage_v2.tool_starts import TOOL_START
from zerg.storage_v2.tool_starts import is_tool_start
from zerg.storage_v2.turn_state import turn_tail

# Version 3 adds parser-owned interaction facts to each render record. Keep
# reading v2 objects so an explicit migration can replay old raw companions;
# new objects must advertise the additive wire contract to older readers.
FORMAT_VERSION = 3
# 1: the catalog's counts and previews were repaired from raw.
# 2: the object's own records hold their final interaction kinds, so a reader
# trusts them and never opens raw (host-normalized-transcripts Phase 6).
SEMANTIC_PROJECTION_VERSION = 2
_READABLE_FORMAT_VERSIONS = frozenset({2, FORMAT_VERSION})
MAX_RENDER_BYTES = 4 * 1024 * 1024
MAX_RENDER_EVENTS = 10_000
MAX_RENDER_COMPRESSED_BYTES = 8 * 1024 * 1024
_ROLES = {"user", "assistant", "tool", "system"}

# Read paths turn `order_time_us` back into an aware UTC datetime, which only
# spans years 1..9999. Sealing the whole i64 would mint an object that the
# detail read cannot serve, so the seal accepts exactly what the read accepts.
_EPOCH = datetime(1970, 1, 1, tzinfo=UTC)
MIN_ORDER_TIME_US = (datetime(1, 1, 1, tzinfo=UTC) - _EPOCH) // timedelta(microseconds=1)
MAX_ORDER_TIME_US = (datetime(9999, 12, 31, 23, 59, 59, 999999, tzinfo=UTC) - _EPOCH) // timedelta(microseconds=1)


class RenderObjectError(RuntimeError):
    pass


class RenderObjectValidationError(RenderObjectError):
    pass


class RenderObjectCorruptError(RenderObjectError):
    pass


@dataclass(frozen=True, slots=True)
class RenderRecord:
    event_id: str
    order_time_us: int
    source_position: int
    event_subordinal: int
    role: str
    content_text: str | None = None
    tool_name: str | None = None
    tool_input_json: object | None = None
    tool_output_text: str | None = None
    tool_call_id: str | None = None
    thread_id: str | None = None
    branch_kind: str | None = None
    parent_uuid: str | None = None
    raw_record_ordinal: int = 0
    # Parser-owned semantic fact. Raw provider records stay in the companion
    # raw object; this field lets render/search consumers avoid reinterpreting
    # user-visible provider control markup.
    interaction_kind: str | None = None
    # Canonical item facts (engine/src/pipeline/items.rs): phase and its
    # source, reasoning visibility, tool intent, turn end, tool outcome. None when the parser
    # asserts nothing, which keeps such records byte-identical.
    item: dict[str, Any] | None = None


# The item facts a parser may assert and the values each may take.
ITEM_FACT_VALUES: dict[str, frozenset[str] | None] = {
    "kind": frozenset({"reasoning", "turn_end", TOOL_START, "compaction"}),
    "phase": frozenset({"commentary", "final"}),
    "phase_source": frozenset({"native", "derived"}),
    "visibility": frozenset({"full", "summary", "withheld"}),
    "end_reason": frozenset({"completed", "interrupted", "aborted", "error", "length", "hook_continued", "unknown"}),
    "intent": None,
    # How a tool call ended when its result row says more than "here is the
    # output": the provider marked it an error, or it returned a handle to
    # work that keeps running in the background.
    "outcome": frozenset({"failed", "background"}),
    # The Longhouse send a user row is (its client_request_id), where the
    # provider recorded the id with the text: a steer delivered by a hook.
    "input_id": None,
    # The time the provider stamped on the row when it is earlier than the
    # row's order time (an Antigravity mid-turn steer). RFC 3339, UTC.
    "provider_time": None,
    # A context compaction record: an object, checked by _validate_compaction.
    "compaction": None,
    # The slash command the provider says it ran for a user row: an object,
    # checked by _validate_command.
    "command": None,
    # The reply that ended the provider's goal.
    "goal_end": frozenset({"complete", "cancelled"}),
}
_COMMAND_NAME = re.compile(r"[A-Za-z0-9_\-:.]{1,64}")
MAX_COMMAND_DESCRIPTION_CHARS = 500
# engine/src/pipeline/items.rs CompactionFacts.
COMPACTION_PARTS = frozenset({"marker", "summary", "whole"})
COMPACTION_KINDS = frozenset({"full", "micro"})
COMPACTION_SUMMARIES = frozenset({"text", "encrypted"})
COMPACTION_COUNTS = ("pre_tokens", "post_tokens", "summary_tokens", "tokens_saved", "duration_ms")
_COMPACTION_KEYS = frozenset({"key", "part", "kind", "trigger", "summary", "derived", "covers", *COMPACTION_COUNTS})
MAX_COMPACTION_ID_BYTES = 255
MAX_COMPACTION_COVERS = 256
MAX_INTENT_BYTES = 2048
# Any client_request_id the server accepts (at most 64 bytes; wake ids carry `:`).
_INPUT_ID = re.compile(r"[A-Za-z0-9_][A-Za-z0-9._:-]{0,127}")


@dataclass(frozen=True, slots=True)
class RenderObjectSpec:
    session_id: UUID
    render_generation: UUID
    parser_revision: str
    ordering_revision: str
    machine_id: str
    provider: str
    opaque_source_id: str
    source_epoch: UUID
    source_envelope_id: str
    records: tuple[RenderRecord, ...]


@dataclass(frozen=True, slots=True)
class SealedRenderObject:
    object_id: str
    object_hash: str
    payload_hash: str
    object_path: str
    uncompressed_size: int
    compressed_size: int
    event_count: int
    first_order_key: str | None
    last_order_key: str | None
    user_messages: int
    assistant_messages: int
    tool_calls: int
    abandoned_events: int
    first_user_message_preview: str | None
    last_visible_text_preview: str | None
    user_turns: tuple[dict[str, object], ...]
    turn_tail: dict[str, object]
    reused: bool
    # The first user message as session-title input: whole up to
    # TITLE_SOURCE_MAX_CHARS, else its head and tail (a preamble often
    # precedes the actual task). The preview stays short for display.
    first_user_message_title_source: str | None = None


@dataclass(frozen=True, slots=True)
class DecodedRenderObject:
    spec: RenderObjectSpec
    object_hash: str
    payload_hash: str


def seal_render_object(root: Path, spec: RenderObjectSpec) -> SealedRenderObject:
    payload = encode_render_object(spec)
    payload_hash = hashlib.sha256(payload).hexdigest()
    # Spend extra CPU only on larger batches. Most interactive writes are small.
    level = 7 if len(payload) >= 64 * 1024 else 3
    compressed = zstandard.ZstdCompressor(level=level, write_checksum=True, write_content_size=True).compress(payload)
    if len(compressed) > MAX_RENDER_COMPRESSED_BYTES:
        raise RenderObjectValidationError("compressed render object exceeds 8 MiB")
    object_hash = hashlib.sha256(compressed).hexdigest()
    relative_path = Path("render") / "v2" / object_hash[:2] / f"{object_hash}.zst"
    final_path = _safe_path(root, relative_path)
    final_path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)

    if final_path.exists():
        with final_path.open("rb") as handle:
            existing = handle.read(MAX_RENDER_COMPRESSED_BYTES + 1)
        if len(existing) > MAX_RENDER_COMPRESSED_BYTES:
            raise RenderObjectCorruptError(f"existing content-addressed render object exceeds 8 MiB: {relative_path}")
        if existing != compressed or hashlib.sha256(existing).hexdigest() != object_hash:
            raise RenderObjectCorruptError(f"existing content-addressed render object is corrupt: {relative_path}")
        reused = True
    else:
        temporary_name: str | None = None
        try:
            with tempfile.NamedTemporaryFile(
                mode="wb",
                prefix=f".{object_hash}.tmp-",
                dir=final_path.parent,
                delete=False,
            ) as handle:
                temporary_name = handle.name
                os.chmod(temporary_name, 0o600)
                handle.write(compressed)
                handle.flush()
                os.fsync(handle.fileno())
            os.replace(temporary_name, final_path)
            temporary_name = None
            _fsync_directory(final_path.parent)
        finally:
            if temporary_name is not None:
                Path(temporary_name).unlink(missing_ok=True)
        reused = False

    aggregate = _aggregate(spec)
    return SealedRenderObject(
        object_id=object_hash,
        object_hash=object_hash,
        payload_hash=payload_hash,
        object_path=relative_path.as_posix(),
        uncompressed_size=len(payload),
        compressed_size=len(compressed),
        event_count=len(spec.records),
        reused=reused,
        **aggregate,
    )


def encode_render_object(spec: RenderObjectSpec) -> bytes:
    _validate_spec(spec)
    payload = {
        "format_version": FORMAT_VERSION,
        "machine_id": spec.machine_id,
        "opaque_source_id": spec.opaque_source_id,
        "ordering_revision": spec.ordering_revision,
        "parser_revision": spec.parser_revision,
        "provider": spec.provider,
        "records": [_record_payload(record) for record in spec.records],
        "render_generation": str(spec.render_generation),
        "session_id": str(spec.session_id),
        "source_envelope_id": spec.source_envelope_id,
        "source_epoch": str(spec.source_epoch),
    }
    encoded = json.dumps(payload, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode("utf-8")
    if len(encoded) > MAX_RENDER_BYTES:
        raise RenderObjectValidationError("render object exceeds 4 MiB")
    return encoded


_RECORD_FIELDS = tuple(field.name for field in fields(RenderRecord))


def _record_payload(record: RenderRecord) -> dict[str, object]:
    # The readers default absent optional fields to None. Keep nested JSON
    # intact, including explicit nulls in tool inputs, without a deep copy.
    return {key: value for key in _RECORD_FIELDS if (value := getattr(record, key)) is not None}


def _is_compaction_id(value: object) -> bool:
    return isinstance(value, str) and bool(value.strip()) and len(value.encode("utf-8")) <= MAX_COMPACTION_ID_BYTES


def _validate_compaction(value: object) -> None:
    if not isinstance(value, dict) or not set(value) <= _COMPACTION_KEYS:
        raise RenderObjectValidationError("render item compaction is not a known shape")
    if not _is_compaction_id(value.get("key")):
        raise RenderObjectValidationError("render item compaction needs a key")
    if value.get("part") not in COMPACTION_PARTS or value.get("kind") not in COMPACTION_KINDS:
        raise RenderObjectValidationError("render item compaction part or kind is not a known value")
    if "summary" in value and value["summary"] not in COMPACTION_SUMMARIES:
        raise RenderObjectValidationError("render item compaction summary is not a known value")
    if "trigger" in value and not (isinstance(value["trigger"], str) and 0 < len(value["trigger"]) <= 32):
        raise RenderObjectValidationError("render item compaction trigger is not a short string")
    for field in COMPACTION_COUNTS:
        if field in value and (type(value[field]) is not int or value[field] < 0):
            raise RenderObjectValidationError(f"render item compaction {field} is not a count")
    derived = value.get("derived", [])
    if not isinstance(derived, list) or not all(field in COMPACTION_COUNTS for field in derived):
        raise RenderObjectValidationError("render item compaction derived names an unknown count")
    covers = value.get("covers", [])
    if not isinstance(covers, list) or len(covers) > MAX_COMPACTION_COVERS or not all(_is_compaction_id(c) for c in covers):
        raise RenderObjectValidationError("render item compaction covers is not a bounded id list")


def _is_utc_time(value: str) -> bool:
    if len(value) > 40 or not value.endswith("Z"):
        return False
    try:
        datetime.fromisoformat(value)
    except ValueError:
        return False
    return True


def _validate_command(value: object) -> None:
    if not isinstance(value, dict) or not set(value) <= {"name", "description", "recognized"}:
        raise RenderObjectValidationError("render item command is not a known shape")
    name = value.get("name")
    if not isinstance(name, str) or not _COMMAND_NAME.fullmatch(name):
        raise RenderObjectValidationError("render item command name is not a command name")
    description = value.get("description")
    if description is not None and (
        not isinstance(description, str) or not description.strip() or len(description) > MAX_COMMAND_DESCRIPTION_CHARS
    ):
        raise RenderObjectValidationError("render item command description is blank or exceeds its bound")
    recognized = value.get("recognized")
    if recognized is not None and not isinstance(recognized, bool):
        raise RenderObjectValidationError("render item command recognized must be a boolean")


def _validate_item(item: object) -> None:
    if not isinstance(item, dict) or not item or not set(item) <= set(ITEM_FACT_VALUES):
        raise RenderObjectValidationError("render item facts are not a known shape")
    for field, value in item.items():
        if field == "compaction":
            _validate_compaction(value)
            continue
        if field == "command":
            _validate_command(value)
            continue
        allowed = ITEM_FACT_VALUES[field]
        if not isinstance(value, str) or (allowed is not None and value not in allowed):
            raise RenderObjectValidationError(f"render item {field} is not a known value")
    intent = item.get("intent")
    if intent is not None and (not intent.strip() or len(intent.encode("utf-8")) > MAX_INTENT_BYTES):
        raise RenderObjectValidationError("render item intent is blank or exceeds its bound")
    if ("phase" in item) != ("phase_source" in item):
        raise RenderObjectValidationError("render item phase needs its source")
    input_id = item.get("input_id")
    if input_id is not None and not _INPUT_ID.fullmatch(input_id):
        raise RenderObjectValidationError("render item input_id is not a client request id")
    provider_time = item.get("provider_time")
    if provider_time is not None and not _is_utc_time(provider_time):
        raise RenderObjectValidationError("render item provider_time is not an RFC 3339 UTC time")


def validate_render_object_spec(spec: RenderObjectSpec) -> None:
    _validate_spec(spec)


def read_render_object(root: Path, object_path: str, *, expected_object_hash: str) -> DecodedRenderObject:
    if not _is_hash(expected_object_hash):
        raise RenderObjectValidationError("expected_object_hash must be lowercase SHA-256 hex")
    relative_path = Path(object_path)
    path = _safe_path(root, relative_path)
    if expected_object_hash not in relative_path.name:
        raise RenderObjectValidationError("render object path is not content-addressed")
    try:
        try:
            with path.open("rb") as handle:
                compressed = handle.read(MAX_RENDER_COMPRESSED_BYTES + 1)
        except FileNotFoundError:
            compressed = read_packed(root, object_path, MAX_RENDER_COMPRESSED_BYTES)
    except OSError as exc:
        raise RenderObjectCorruptError(f"render object is unreadable: {relative_path}") from exc
    if len(compressed) > MAX_RENDER_COMPRESSED_BYTES or hashlib.sha256(compressed).hexdigest() != expected_object_hash:
        raise RenderObjectCorruptError("render object compressed hash mismatch")
    try:
        payload = zstandard.ZstdDecompressor().decompress(compressed, max_output_size=MAX_RENDER_BYTES)
    except zstandard.ZstdError as exc:
        raise RenderObjectCorruptError("render object zstd payload is corrupt") from exc
    spec = decode_render_object(payload)
    return DecodedRenderObject(
        spec=spec,
        object_hash=expected_object_hash,
        payload_hash=hashlib.sha256(payload).hexdigest(),
    )


def decode_render_object(payload: bytes) -> RenderObjectSpec:
    if len(payload) > MAX_RENDER_BYTES:
        raise RenderObjectCorruptError("render object exceeds 4 MiB")
    try:
        decoded = json.loads(payload)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise RenderObjectCorruptError("render object JSON is invalid") from exc
    expected = {
        "format_version",
        "machine_id",
        "opaque_source_id",
        "ordering_revision",
        "parser_revision",
        "provider",
        "records",
        "render_generation",
        "session_id",
        "source_envelope_id",
        "source_epoch",
    }
    if not isinstance(decoded, dict) or set(decoded) != expected or decoded["format_version"] not in _READABLE_FORMAT_VERSIONS:
        raise RenderObjectCorruptError("render object shape/version is invalid")
    try:
        records = tuple(RenderRecord(**record) for record in decoded["records"])
        spec = RenderObjectSpec(
            session_id=UUID(decoded["session_id"]),
            render_generation=UUID(decoded["render_generation"]),
            parser_revision=decoded["parser_revision"],
            ordering_revision=decoded["ordering_revision"],
            machine_id=decoded["machine_id"],
            provider=decoded["provider"],
            opaque_source_id=decoded["opaque_source_id"],
            source_epoch=UUID(decoded["source_epoch"]),
            source_envelope_id=decoded["source_envelope_id"],
            records=records,
        )
        _validate_spec(spec)
    except (TypeError, ValueError, RenderObjectValidationError) as exc:
        raise RenderObjectCorruptError("render object facts violate the render contract") from exc
    return spec


def _validate_spec(spec: RenderObjectSpec) -> None:
    if len(spec.records) > MAX_RENDER_EVENTS:
        raise RenderObjectValidationError("render object exceeds 10000 events")
    if not spec.parser_revision or len(spec.parser_revision.encode()) > 128:
        raise RenderObjectValidationError("parser_revision must contain 1 to 128 UTF-8 bytes")
    if not spec.ordering_revision or len(spec.ordering_revision.encode()) > 128:
        raise RenderObjectValidationError("ordering_revision must contain 1 to 128 UTF-8 bytes")
    if not _is_hash(spec.source_envelope_id):
        raise RenderObjectValidationError("source_envelope_id must be lowercase SHA-256 hex")
    previous: tuple[int, str, str, str, str, int, int] | None = None
    for record in spec.records:
        if not record.event_id or len(record.event_id.encode()) > 255:
            raise RenderObjectValidationError("render event_id must contain 1 to 255 UTF-8 bytes")
        if not MIN_ORDER_TIME_US <= record.order_time_us <= MAX_ORDER_TIME_US:
            raise RenderObjectValidationError("render order_time_us is outside the representable timestamp range")
        if not 0 <= record.source_position < 1 << 64 or not 0 <= record.event_subordinal < 1 << 32:
            raise RenderObjectValidationError("render source position/subordinal is out of range")
        if record.role not in _ROLES or not 0 <= record.raw_record_ordinal < MAX_RENDER_EVENTS:
            raise RenderObjectValidationError("render role or raw locator is invalid")
        for field, maximum in (
            ("content_text", 2 * 1024 * 1024),
            ("tool_name", 255),
            ("tool_output_text", 2 * 1024 * 1024),
            ("tool_call_id", 255),
            ("thread_id", 255),
            ("branch_kind", 64),
            ("parent_uuid", 255),
            ("interaction_kind", 64),
        ):
            value = getattr(record, field)
            if value is not None and (not isinstance(value, str) or len(value.encode("utf-8")) > maximum):
                raise RenderObjectValidationError(f"render {field} is invalid or exceeds its bound")
        if record.item is not None:
            _validate_item(record.item)
        if record.interaction_kind is not None and record.interaction_kind not in VALID_INTERACTION_KINDS:
            raise RenderObjectValidationError("render interaction_kind is not a known semantic fact")
        if record.tool_input_json is not None:
            try:
                tool_json = json.dumps(record.tool_input_json, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
            except (TypeError, ValueError) as exc:
                raise RenderObjectValidationError("render tool_input_json is not JSON-serializable") from exc
            if len(tool_json.encode("utf-8")) > 2 * 1024 * 1024:
                raise RenderObjectValidationError("render tool_input_json exceeds its bound")
        key = _order_key_tuple(spec, record)
        if previous is not None and key <= previous:
            raise RenderObjectValidationError("render events must be strictly ordered")
        previous = key


def _order_key_tuple(spec: RenderObjectSpec, record: RenderRecord) -> tuple[int, str, str, str, str, int, int]:
    return (
        record.order_time_us,
        spec.machine_id,
        spec.provider,
        spec.opaque_source_id,
        str(spec.source_epoch),
        record.source_position,
        record.event_subordinal,
    )


def _order_key(spec: RenderObjectSpec, record: RenderRecord) -> str:
    values = _order_key_tuple(spec, record)
    return json.dumps(values, ensure_ascii=False, separators=(",", ":"))


def _aggregate(spec: RenderObjectSpec) -> dict[str, object]:
    records = spec.records
    semantic_records = tuple(
        record
        for record in records
        if semantic_event_included(
            spec.provider,
            role=record.role,
            content_text=record.content_text,
            interaction_kind=record.interaction_kind,
        )
    )
    conversation_records = tuple(record for record in semantic_records if record.interaction_kind != INTERACTION_PROVIDER_NOTIFICATION)
    user_records = tuple(record for record in conversation_records if record.role == "user")
    shown_ids = {id(record) for record in user_records}
    first_user = next((record.content_text for record in user_records if record.content_text), None)
    last_visible = next(
        (
            record.content_text or record.tool_output_text
            for record in reversed(conversation_records)
            if record.content_text or record.tool_output_text
        ),
        None,
    )
    return {
        "first_order_key": _order_key(spec, records[0]) if records else None,
        "last_order_key": _order_key(spec, records[-1]) if records else None,
        "user_messages": len(user_records),
        "assistant_messages": sum(
            record.role == "assistant" and record.tool_name is None and record.branch_kind not in {"abandoned", "reasoning"}
            for record in records
        ),
        # A provisional start is replaced by its complete call row, so it is not a second call.
        "tool_calls": sum(record.tool_name is not None and not is_tool_start(record.item) for record in records),
        "abandoned_events": sum(record.branch_kind == "abandoned" for record in semantic_records),
        "first_user_message_preview": _preview(first_user),
        "first_user_message_title_source": title_source_excerpt(first_user),
        "last_visible_text_preview": _preview(last_visible),
        "user_turns": tuple(_user_turn(spec, record, turn=id(record) in shown_ids) for record in records if record.role == "user"),
        "turn_tail": turn_tail(spec.provider, records),
    }


def _user_turn(spec: RenderObjectSpec, record: RenderRecord, *, turn: bool) -> dict[str, object]:
    """One user-role record for the session turn index.

    ``turn`` marks the records the transcript shows as user messages (the ones
    ``user_messages`` counts). The others are kept, without a preview, because
    the transcript's branch rule compares every user record that shares a
    parent. Only normalized record fields, so every provider adapter feeds it
    the same way.
    """

    return {
        "event_id": record.event_id,
        "order_key": list(_order_key_tuple(spec, record)),
        "parent_uuid": record.parent_uuid or None,
        "branch_kind": record.branch_kind or None,
        "turn": turn,
        "preview": _turn_preview(record.content_text) if turn else None,
    }


# Pasted text and attachments ride inside wrapper tags that the web preview
# collapses to a marker (web/src/shared/session/promptPreview.ts). Keeping only
# the start of each block's body lets the words typed after a long paste fit in
# the preview instead of being cut off by it.
_WRAPPED_BLOCK = re.compile(r"(<(pasted_content|attachment)\b[^>]*>)([\s\S]*?)(</\2\s*>|$)", re.IGNORECASE)
_WRAPPED_BODY_CHARS = 120


def _turn_preview(value: str | None) -> str | None:
    if not value:
        return None
    shortened = _WRAPPED_BLOCK.sub(
        lambda match: match.group(1) + match.group(3)[:_WRAPPED_BODY_CHARS] + match.group(4),
        value,
    )
    return _preview(shortened) or None


def aggregate_render_object(spec: RenderObjectSpec) -> dict[str, object]:
    """Return the derived catalog facts for an already-validated render spec."""

    _validate_spec(spec)
    return _aggregate(spec)


def _preview(value: str | None) -> str | None:
    if value is None:
        return None
    return value[:500]


TITLE_SOURCE_MAX_CHARS = 6000
TITLE_SOURCE_SIDE_CHARS = 3000
TITLE_SOURCE_GAP = "\n[…]\n"
# Bound for validators: every character may be four UTF-8 bytes.
TITLE_SOURCE_MAX_BYTES = 4 * (TITLE_SOURCE_MAX_CHARS + len(TITLE_SOURCE_GAP))


def title_source_excerpt(value: str | None) -> str | None:
    """Whole text up to TITLE_SOURCE_MAX_CHARS, else its first and last 3,000 characters."""
    if not value:
        return None
    if len(value) <= TITLE_SOURCE_MAX_CHARS:
        return value
    return value[:TITLE_SOURCE_SIDE_CHARS] + TITLE_SOURCE_GAP + value[-TITLE_SOURCE_SIDE_CHARS:]


def _safe_path(root: Path, relative: Path) -> Path:
    if relative.is_absolute() or not relative.parts or ".." in relative.parts:
        raise RenderObjectValidationError("render object path must be safe and relative")
    resolved_root = root.expanduser().resolve()
    resolved = (resolved_root / relative).resolve()
    if resolved != resolved_root and resolved_root not in resolved.parents:
        raise RenderObjectValidationError("render object path escapes storage root")
    return resolved


def _fsync_directory(path: Path) -> None:
    descriptor = os.open(path, os.O_RDONLY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def _is_hash(value: object) -> bool:
    return isinstance(value, str) and len(value) == 64 and all(character in "0123456789abcdef" for character in value)


__all__ = [
    "MAX_ORDER_TIME_US",
    "MIN_ORDER_TIME_US",
    "DecodedRenderObject",
    "RenderObjectCorruptError",
    "RenderObjectError",
    "RenderObjectSpec",
    "RenderObjectValidationError",
    "RenderRecord",
    "SEMANTIC_PROJECTION_VERSION",
    "SealedRenderObject",
    "aggregate_render_object",
    "decode_render_object",
    "encode_render_object",
    "read_render_object",
    "seal_render_object",
    "validate_render_object_spec",
]
