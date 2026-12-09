"""RPC request payload validators and normalizers for catalogd."""

from __future__ import annotations

import json
import re
import uuid
from datetime import UTC
from datetime import datetime
from pathlib import Path

from zerg.storage_v2.fields import bounded_text
from zerg.storage_v2.fields import canonical_text
from zerg.storage_v2.fields import parse_session_facts
from zerg.storage_v2.render_objects import SEMANTIC_PROJECTION_VERSION
from zerg.storage_v2.render_objects import TITLE_SOURCE_MAX_BYTES
from zerg.storage_v2.turn_state import validate_turn_tail


def _input_link_candidates(raw_candidates: object) -> list[dict[str, object]]:
    """Validated user-event candidates for linking delivered sends (see session_input_links)."""

    if not isinstance(raw_candidates, list) or len(raw_candidates) > 1_000:
        raise ValueError("candidates must be a bounded list")
    candidates: list[dict[str, object]] = []
    for item in raw_candidates:
        if not isinstance(item, dict) or not {"event_id", "timestamp", "text"} <= set(item) <= {
            "event_id",
            "timestamp",
            "text",
            "input_id",
        }:
            raise ValueError("each candidate needs event_id, timestamp, and text, and may name its input_id")
        if not isinstance(item["event_id"], str) or not item["event_id"]:
            raise ValueError("candidate event_id must be a non-empty string")
        if not isinstance(item["text"], str):
            raise ValueError("candidate text must be a string")
        input_id = item.get("input_id")
        if input_id is not None and (not isinstance(input_id, str) or not input_id):
            raise ValueError("candidate input_id must be a non-empty string")
        candidates.append(
            {
                "event_id": item["event_id"],
                "timestamp": _parse_datetime(item["timestamp"], "timestamp"),
                "text": item["text"],
                **({"input_id": input_id} if input_id else {}),
            }
        )
    return candidates


_STORAGE_PROVIDER_RE = re.compile(r"[a-z0-9][a-z0-9_-]{0,31}\Z")


def _canonical_uuid(value: object, field: str) -> uuid.UUID:
    try:
        parsed = uuid.UUID(value) if isinstance(value, str) else None
    except ValueError:
        parsed = None
    if parsed is None or str(parsed) != value:
        raise ValueError(f"{field} must be a canonical UUID")
    return parsed


def _validate_storage_identity_fields(params: dict) -> None:
    params["tenant_id"] = canonical_text(params["tenant_id"], field="tenant_id", maximum_bytes=255)
    params["machine_id"] = canonical_text(params["machine_id"], field="machine_id", maximum_bytes=255)
    params["opaque_source_id"] = canonical_text(params["opaque_source_id"], field="opaque_source_id", maximum_bytes=4_096)
    provider = params["provider"]
    if not isinstance(provider, str) or _STORAGE_PROVIDER_RE.fullmatch(provider) is None:
        raise ValueError("provider must be canonical lowercase ASCII")
    if params["range_kind"] not in {"byte_offset", "record_ordinal"}:
        raise ValueError("range_kind must be byte_offset or record_ordinal")


PROVIDER_FACT_KINDS = frozenset(
    {
        "turn.duration",
        "turn.end",
        "step.thinking",
        "session.recap",
        "session.goal",
        "session.title",
        "session.cost",
        "session.permission_mode",
        "session.worktree",
        "step.usage",
        "step.api_error",
        "message.phase",
        "tool.intent",
        "input.queue",
        "context.compaction",
        "delegation.metadata",
        "delegation.spawn",
        "delegation.activity",
        "delegation.background",
        "delegation.waiting",
        "delegation.scheduled",
        "delegation.task_notification",
        "session.checklist",
        # What the laptop parser read from outside the shipped bytes (git
        # resolution, sidecars, source identity), so the host can rebuild the
        # render from raw. Source-tier: never served, never dropped by a rebuild.
        "capture.witness",
    }
)
_PROVIDER_FACT_PAYLOAD_MAX_BYTES = 8_192
_CAPTURE_FACT_PAYLOAD_MAX_BYTES = 65_536
_DELEGATION_METADATA_MAX_CHARS = 8_192
_DELEGATION_CHILD_LIMIT = 256


def _validate_delegation_metadata(value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        raise ValueError("delegation metadata must be an object")
    try:
        encoded = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    except (TypeError, ValueError) as exc:
        raise ValueError("delegation metadata must contain JSON values") from exc
    if len(encoded) > _DELEGATION_METADATA_MAX_CHARS:
        raise ValueError("delegation metadata exceeds 8192 characters")
    return value


def _validate_native_id(value: object, field: str) -> str:
    return canonical_text(value, field=field, maximum_bytes=255)


def _validate_delegation_payload(kind: str, payload: object) -> dict[str, object]:
    if kind == "delegation.metadata":
        if not isinstance(payload, dict) or set(payload) not in (
            {"provider_session_id", "metadata"},
            {"provider_session_id", "parent_provider_session_id", "metadata"},
        ):
            raise ValueError("delegation.metadata payload has invalid fields")
        parsed: dict[str, object] = {
            "provider_session_id": _validate_native_id(payload["provider_session_id"], "provider_session_id"),
            "metadata": _validate_delegation_metadata(payload["metadata"]),
        }
        if "parent_provider_session_id" in payload:
            parsed["parent_provider_session_id"] = _validate_native_id(
                payload["parent_provider_session_id"],
                "parent_provider_session_id",
            )
        return parsed
    if kind == "delegation.spawn":
        if not isinstance(payload, dict) or set(payload) != {"children"}:
            raise ValueError("delegation.spawn payload has invalid fields")
        children = payload["children"]
        if not isinstance(children, list) or len(children) > _DELEGATION_CHILD_LIMIT:
            raise ValueError("delegation.spawn children must contain at most 256 items")
        parsed_children: list[dict[str, object]] = []
        for child in children:
            if not isinstance(child, dict) or set(child) not in (
                {"provider_session_id", "metadata"},
                {"provider_session_id", "parent_tool_call_id", "metadata"},
            ):
                raise ValueError("delegation.spawn child has invalid fields")
            parsed_child: dict[str, object] = {
                "provider_session_id": _validate_native_id(child["provider_session_id"], "provider_session_id"),
                "metadata": _validate_delegation_metadata(child["metadata"]),
            }
            if "parent_tool_call_id" in child:
                parsed_child["parent_tool_call_id"] = canonical_text(
                    child["parent_tool_call_id"],
                    field="parent_tool_call_id",
                    maximum_bytes=255,
                )
            parsed_children.append(parsed_child)
        return {"children": parsed_children}
    if kind == "delegation.activity":
        optional = {"event_id", "occurred_at_ms"}
        if not isinstance(payload, dict) or set(payload) - {"provider_session_id", "kind", "metadata"} - optional:
            raise ValueError("delegation.activity payload has invalid fields")
        if set(payload) < {"provider_session_id", "kind", "metadata"}:
            raise ValueError("delegation.activity payload is missing fields")
        parsed = {
            "provider_session_id": _validate_native_id(payload["provider_session_id"], "provider_session_id"),
            "kind": canonical_text(payload["kind"], field="kind", maximum_bytes=255),
            "metadata": _validate_delegation_metadata(payload["metadata"]),
        }
        if "event_id" in payload:
            parsed["event_id"] = canonical_text(payload["event_id"], field="event_id", maximum_bytes=255)
        if "occurred_at_ms" in payload:
            occurred_at_ms = payload["occurred_at_ms"]
            if type(occurred_at_ms) is not int or not -(1 << 63) <= occurred_at_ms < 1 << 63:
                raise ValueError("delegation.activity occurred_at_ms must be a signed 64-bit integer")
            parsed["occurred_at_ms"] = occurred_at_ms
        return parsed
    if kind == "delegation.waiting":
        if not isinstance(payload, dict):
            raise ValueError("delegation.waiting facts need a non-negative integer count")
        resolved_count = payload.get("count")
        if type(resolved_count) is not int:
            resolved_count = payload.get("pending_background_agents")
        if type(resolved_count) is not int or resolved_count < 0:
            raise ValueError("delegation.waiting facts need a non-negative integer count")
        return {**payload, "count": resolved_count}
    if kind in {"delegation.background", "delegation.scheduled", "delegation.task_notification"}:
        if not isinstance(payload, dict):
            raise ValueError(f"{kind} payload must be a JSON object")
        return dict(payload)
    return payload if isinstance(payload, dict) else {}


def _validate_provider_fact(item: object, *, range_start: int | None, range_end: int | None) -> dict[str, object]:
    """One typed provider fact; the error names what is wrong with it."""
    if not isinstance(item, dict) or set(item) != {"kind", "at", "source_position", "payload"}:
        raise ValueError("each provider fact needs kind, at, source_position and payload")
    kind = item["kind"]
    if not isinstance(kind, str) or kind not in PROVIDER_FACT_KINDS:
        raise ValueError(f"provider fact kind {kind!r} is not catalogued")
    position = item["source_position"]
    if type(position) is not int or not 0 <= position < 1 << 64:
        raise ValueError("provider fact source_position must be an unsigned 64-bit integer")
    if range_start is not None and range_end is not None and not range_start <= position < range_end:
        raise ValueError("provider fact source_position is outside the envelope")
    payload = item["payload"]
    if not isinstance(payload, dict):
        raise ValueError("provider fact payload must be a small JSON object")
    try:
        payload_size = len(json.dumps(payload, ensure_ascii=False, separators=(",", ":")))
    except (TypeError, ValueError) as exc:
        raise ValueError("provider fact payload must be a small JSON object") from exc
    if payload_size > (_CAPTURE_FACT_PAYLOAD_MAX_BYTES if kind.startswith("capture.") else _PROVIDER_FACT_PAYLOAD_MAX_BYTES):
        raise ValueError("provider fact payload must be a small JSON object")
    if kind.startswith("delegation."):
        payload = _validate_delegation_payload(kind, payload)
    if kind == "turn.duration" and type(payload.get("duration_ms")) is not int:
        raise ValueError("turn.duration facts need an integer duration_ms")
    if kind == "session.checklist":
        op = payload.get("op")
        items = payload.get("items")
        if op not in {"replace", "upsert"}:
            raise ValueError("session.checklist facts need op 'replace' or 'upsert'")
        if not isinstance(items, list) or not items or len(items) > 64:
            raise ValueError("session.checklist facts need 1..64 items")
        for entry in items:
            if not isinstance(entry, dict):
                raise ValueError("session.checklist items must be JSON objects")
            if op == "replace" and not (isinstance(entry.get("title"), str) and entry["title"].strip()):
                raise ValueError("session.checklist replace items need non-empty title")
            if op == "upsert" and not (
                (isinstance(entry.get("id"), str) and entry["id"].strip())
                or (isinstance(entry.get("title"), str) and entry["title"].strip())
            ):
                raise ValueError("session.checklist upsert items need id or title")
    if kind == "session.recap" and not (isinstance(payload.get("text"), str) and payload["text"].strip()):
        raise ValueError("session.recap facts need non-empty text")
    if kind == "session.goal" and not (isinstance(payload.get("status"), str) and payload["status"].strip()):
        raise ValueError("session.goal facts need a non-empty status")
    if kind == "session.title" and not (isinstance(payload.get("title"), str) and payload["title"].strip()):
        raise ValueError("session.title facts need a non-empty title")
    if kind == "step.usage" and type(payload.get("output_tokens")) is not int:
        raise ValueError("step.usage facts need integer output_tokens")
    if kind == "context.compaction" and not any(
        type(payload.get(key)) is int for key in ("pre_tokens", "post_tokens", "replacement_items", "tokens_saved")
    ):
        raise ValueError("context.compaction facts need pre_tokens, post_tokens, replacement_items or tokens_saved")
    if kind == "turn.end" and not (isinstance(payload.get("outcome"), str) and payload["outcome"].strip()):
        raise ValueError("turn.end facts need a non-empty outcome")
    if kind == "message.phase" and payload.get("phase") not in {"commentary", "final_answer"}:
        raise ValueError("message.phase facts need phase commentary or final_answer")
    if kind == "step.thinking" and type(payload.get("block_count")) is not int:
        raise ValueError("step.thinking facts need integer block_count")
    if kind == "session.permission_mode":
        mode_value = payload.get("permission_mode")
        if not (isinstance(mode_value, str) and mode_value.strip()):
            fallback_mode = payload.get("mode")
            if isinstance(fallback_mode, str) and fallback_mode.strip():
                payload = {**payload, "permission_mode": fallback_mode.strip()}
            else:
                raise ValueError("session.permission_mode facts need a non-empty permission_mode")
    return {
        "kind": kind,
        "at": _parse_datetime(item["at"], "provider fact at"),
        "source_position": position,
        "payload": payload,
    }


def _partition_provider_facts(
    value: object, *, range_start: int | None = None, range_end: int | None = None
) -> tuple[tuple[dict[str, object], ...], tuple[str, ...]]:
    """The facts worth keeping, and why the rest were dropped.

    Facts are derived from bytes the same envelope carries. A malformed fact
    must never cost the raw commit: rejecting the envelope would park the
    source cursor behind it and every later transcript line with it. The
    commit path keeps what validates and names what it dropped; the insert
    RPC stays strict through `_validate_provider_facts`.
    """
    if not isinstance(value, list):
        return (), ("provider_facts must be a list",)
    parsed: list[dict[str, object]] = []
    dropped: list[str] = []
    seen: set[tuple[int, str]] = set()
    for index, item in enumerate(value):
        if index >= 1_000:
            dropped.append(f"provider_facts truncated at 1000 facts ({len(value)} sent)")
            break
        try:
            fact = _validate_provider_fact(item, range_start=range_start, range_end=range_end)
        except ValueError as exc:
            dropped.append(str(exc))
            continue
        key = (int(fact["source_position"]), str(fact["kind"]))
        if key in seen:
            dropped.append("provider_facts must not repeat a source position and kind")
            continue
        seen.add(key)
        parsed.append(fact)
    return tuple(parsed), tuple(dropped)


def _validate_provider_facts(
    value: object, *, range_start: int | None = None, range_end: int | None = None
) -> tuple[dict[str, object], ...]:
    """Strict form: the first defect rejects the whole request."""
    if not isinstance(value, list) or len(value) > 1_000:
        raise ValueError("provider_facts must contain at most 1000 facts")
    parsed, dropped = _partition_provider_facts(value, range_start=range_start, range_end=range_end)
    if dropped:
        raise ValueError(dropped[0])
    return parsed


def _validate_raw_object_commit(params: dict) -> None:
    if params["protocol_version"] != 2:
        raise ValueError("protocol_version must be 2")
    _validate_storage_identity_fields(params)
    params["session_id"] = _canonical_uuid(params["session_id"], "session_id")
    params["source_epoch"] = _canonical_uuid(params["source_epoch"], "source_epoch")
    predecessor = params["predecessor_source_epoch"]
    params["predecessor_source_epoch"] = _canonical_uuid(predecessor, "predecessor_source_epoch") if predecessor is not None else None
    params["epoch_opened_at"] = _parse_datetime(params["epoch_opened_at"], "epoch_opened_at")
    for field in ("range_start", "range_end"):
        value = params[field]
        if type(value) is not int or not 0 <= value < 1 << 64:
            raise ValueError(f"{field} must be an unsigned 64-bit integer")
    if params["range_start"] > params["range_end"]:
        raise ValueError("source range must be half-open with start <= end")
    hashes = params["record_hashes"]
    if not isinstance(hashes, list) or len(hashes) > 10_000 or any(not _is_hash(value) for value in hashes):
        raise ValueError("record_hashes must contain at most 10000 lowercase SHA-256 values")
    if params["range_start"] == params["range_end"] and hashes:
        raise ValueError("an empty range cannot contain records")
    if params["range_start"] < params["range_end"] and not hashes:
        raise ValueError("a non-empty range must contain records")
    params["record_hashes"] = tuple(bytes.fromhex(value) for value in hashes)
    for field in ("envelope_id", "object_hash", "payload_hash", "compressed_hash"):
        if not _is_hash(params[field]):
            raise ValueError(f"{field} must be lowercase SHA-256 hex")
    if params["object_hash"] != params["compressed_hash"]:
        raise ValueError("object_hash must equal the compressed-file hash")
    path = canonical_text(params["object_path"], field="object_path", maximum_bytes=2_048)
    path_parts = Path(path).parts
    if Path(path).is_absolute() or ".." in path_parts or path in {".", ""}:
        raise ValueError("object_path must be a safe relative path")
    if params["object_hash"] not in path:
        raise ValueError("object_path must be content-addressed by object_hash")
    # Raw record bytes are capped at 32 MiB. The self-describing object adds a
    # bounded header plus one 12-byte position/length tuple per record.
    for field, maximum in (("uncompressed_size", 33 * 1024 * 1024), ("compressed_size", 40 * 1024 * 1024)):
        value = params[field]
        if type(value) is not int or not 0 <= value <= maximum:
            raise ValueError(f"{field} exceeds its storage-v2 bound")
    if params["provenance_kind"] not in {
        "native",
        "legacy_source_lines",
        "legacy_fallback",
        "legacy_normalized_event",
    }:
        raise ValueError("provenance_kind is invalid")
    if params["render_state"] not in {"ready", "pending", "failed"}:
        raise ValueError("render_state is invalid")
    media_refs = params["media_refs"]
    if not isinstance(media_refs, list) or len(media_refs) > 1_000:
        raise ValueError("media_refs must contain at most 1000 references")
    parsed_media_refs: list[dict[str, object]] = []
    ref_keys: set[tuple[str, int, str]] = set()
    for item in media_refs:
        if not isinstance(item, dict) or set(item) != {"media_hash", "source_position", "ref_key", "availability"}:
            raise ValueError("media_refs contains an invalid reference")
        if not _is_hash(item["media_hash"]):
            raise ValueError("media ref hash must be lowercase SHA-256 hex")
        source_position = item["source_position"]
        if type(source_position) is not int or not params["range_start"] <= source_position < params["range_end"]:
            raise ValueError("media ref source_position is outside the envelope")
        ref_key = bounded_text(item["ref_key"], "media ref_key", 255)
        availability = item["availability"]
        if availability not in {"available", "missing"}:
            raise ValueError("media ref availability must be available or missing")
        key = (item["media_hash"], source_position, ref_key)
        if key in ref_keys:
            raise ValueError("media_refs must not contain duplicates")
        ref_keys.add(key)
        parsed_media_refs.append(
            {
                "media_hash": item["media_hash"],
                "source_position": source_position,
                "ref_key": ref_key,
                "availability": availability,
            }
        )
    params["media_refs"] = tuple(parsed_media_refs)
    projectors = params["projectors"]
    if not isinstance(projectors, list) or len(projectors) > 16:
        raise ValueError("projectors must contain at most 16 names")
    parsed_projectors = tuple(_projector_name(value) for value in projectors)
    if len(parsed_projectors) != len(set(parsed_projectors)):
        raise ValueError("projectors must not contain duplicates")
    params["projectors"] = parsed_projectors
    params["render_manifest"] = _validate_render_manifest(params["render_manifest"], render_state=params["render_state"])
    owner_id = params["owner_id"]
    if owner_id is not None:
        params["owner_id"] = canonical_text(owner_id, field="owner_id", maximum_bytes=64)
    session_facts = parse_session_facts(params["session_facts"])
    for field in ("started_at", "last_activity_at", "ended_at"):
        if session_facts[field] is not None:
            session_facts[field] = datetime.fromisoformat(session_facts[field])
    params["session_facts"] = session_facts
    params["conversation_resets"] = _validate_conversation_resets(params["conversation_resets"])
    params["sealed_at"] = _parse_datetime(params["sealed_at"], "sealed_at")


def _validate_conversation_resets(value: object) -> tuple[dict, ...]:
    """Validate native-id rotations extracted from conversation_reset records."""

    if not isinstance(value, list) or len(value) > 32:
        raise ValueError("conversation_resets must contain at most 32 rotations")
    resets: list[dict] = []
    for item in value:
        if not isinstance(item, dict) or set(item) != {"previous_provider_session_id", "provider_session_id"}:
            raise ValueError("conversation_resets contains an invalid rotation")
        new_id = canonical_text(item["provider_session_id"], field="provider_session_id", maximum_bytes=255)
        previous = item["previous_provider_session_id"]
        if previous is not None:
            previous = canonical_text(previous, field="previous_provider_session_id", maximum_bytes=255)
        resets.append({"previous_provider_session_id": previous, "provider_session_id": new_id})
    return tuple(resets)


def _validate_render_manifest(value: object, *, render_state: str) -> dict | None:
    if value is None:
        if render_state == "ready":
            raise ValueError("ready render_state requires render_manifest")
        return None
    if render_state not in {"ready", "pending"} or not isinstance(value, dict):
        raise ValueError("render_manifest is allowed only for ready or pending render_state")
    expected = {
        "generation_id",
        "parser_revision",
        "ordering_revision",
        "object_id",
        "object_hash",
        "payload_hash",
        "object_path",
        "uncompressed_size",
        "compressed_size",
        "event_count",
        "first_order_key",
        "last_order_key",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "abandoned_events",
        "first_user_message_preview",
        "last_visible_text_preview",
        "user_turns",
        "semantic_projection_version",
    }
    optional = {
        "semantic_projection_version",
        "abandoned_events",
        "user_turns",
        "turn_tail",
        "render_source",
        "object_parser_revision",
        "host_generation",
        # Absent from manifests sealed before it existed.
        "first_user_message_title_source",
    }
    expected |= optional
    if not expected - optional <= set(value) <= expected:
        raise ValueError("render_manifest has invalid fields")
    result = dict(value)
    if result.get("render_source") not in (None, "host", "laptop"):
        raise ValueError("render_manifest.render_source must be host or laptop")
    if result.get("object_parser_revision") is not None:
        result["object_parser_revision"] = canonical_text(
            result["object_parser_revision"], field="object_parser_revision", maximum_bytes=128
        )
    if result.get("host_generation") not in (None, True, False):
        raise ValueError("render_manifest.host_generation must be a boolean")
    result.setdefault("semantic_projection_version", 0)
    result.setdefault("abandoned_events", None)
    result["generation_id"] = _canonical_uuid(result["generation_id"], "generation_id")
    for field in ("parser_revision", "ordering_revision"):
        result[field] = canonical_text(result[field], field=field, maximum_bytes=128)
    for field in ("object_id", "object_hash", "payload_hash"):
        if not _is_hash(result[field]):
            raise ValueError(f"render_manifest.{field} must be lowercase SHA-256 hex")
    if result["object_id"] != result["object_hash"]:
        raise ValueError("render_manifest object_id must equal object_hash")
    path = canonical_text(result["object_path"], field="render object_path", maximum_bytes=2_048)
    if Path(path).is_absolute() or ".." in Path(path).parts or result["object_hash"] not in path:
        raise ValueError("render object_path must be safe and content-addressed")
    for field, maximum in (
        ("uncompressed_size", 4 * 1024 * 1024),
        ("compressed_size", 8 * 1024 * 1024),
        ("event_count", 10_000),
        ("user_messages", 10_000),
        ("assistant_messages", 10_000),
        ("tool_calls", 10_000),
    ):
        if type(result[field]) is not int or not 0 <= result[field] <= maximum:
            raise ValueError(f"render_manifest.{field} exceeds its bound")
    abandoned_events = result["abandoned_events"]
    if abandoned_events is not None and (type(abandoned_events) is not int or not 0 <= abandoned_events <= result["event_count"]):
        raise ValueError("render_manifest.abandoned_events exceeds its bound")
    if (
        type(result["semantic_projection_version"]) is not int
        or not 0 <= result["semantic_projection_version"] <= SEMANTIC_PROJECTION_VERSION
    ):
        raise ValueError("render_manifest.semantic_projection_version is invalid")
    for field in ("first_order_key", "last_order_key"):
        raw = result[field]
        if raw is not None:
            result[field] = canonical_text(raw, field=f"render_manifest.{field}", maximum_bytes=4_096)
            _validate_render_order_key(result[field], field)
    for field in ("first_user_message_preview", "last_visible_text_preview"):
        raw = result[field]
        if raw is not None:
            result[field] = bounded_text(raw, f"render_manifest.{field}", 2_000)
    result.setdefault("first_user_message_title_source", None)
    if result["first_user_message_title_source"] is not None:
        result["first_user_message_title_source"] = bounded_text(
            result["first_user_message_title_source"], "render_manifest.first_user_message_title_source", TITLE_SOURCE_MAX_BYTES
        )
    result["user_turns"] = _user_turns_json(result.get("user_turns"), result["user_messages"], "render_manifest")
    result["turn_tail"] = validate_turn_tail(result.get("turn_tail"))
    if result["event_count"] == 0 and (result["first_order_key"] is not None or result["last_order_key"] is not None):
        raise ValueError("empty render object cannot have order keys")
    if result["event_count"] > 0 and (result["first_order_key"] is None or result["last_order_key"] is None):
        raise ValueError("non-empty render object requires order keys")
    return result


_USER_TURN_FIELDS = frozenset({"event_id", "order_key", "parent_uuid", "branch_kind", "turn", "preview"})


def _user_turns_json(value: object, user_messages: int, label: str) -> str | None:
    """A render object's turn list as canonical JSON text, or None to fall back to decoding.

    The turn list is derived from the immutable object, so a list this check
    does not accept is dropped (the turn index then decodes the object) and
    never fails the commit or repair that carries it. Exactly ``user_messages``
    entries must be marked ``turn`` so the index cannot disagree with the counts.
    """

    if not isinstance(value, list) or len(value) > 10_000:
        return None
    if sum(1 for turn in value if isinstance(turn, dict) and turn.get("turn") is True) != user_messages:
        return None
    turns: list[dict[str, object]] = []
    for turn in value:
        if not isinstance(turn, dict) or set(turn) != _USER_TURN_FIELDS or type(turn["turn"]) is not bool:
            return None
        order_key = turn["order_key"]
        if not isinstance(order_key, list):
            return None
        try:
            _validate_render_order_key(json.dumps(order_key), f"{label}.user_turns.order_key")
        except (TypeError, ValueError):
            return None
        event_id = turn["event_id"]
        if not isinstance(event_id, str) or not event_id or len(event_id.encode("utf-8")) > 1_024:
            return None
        optional: dict[str, str | None] = {}
        for field, maximum in (("parent_uuid", 1_024), ("branch_kind", 64), ("preview", 2_000)):
            raw = turn[field]
            if raw is not None and (not isinstance(raw, str) or len(raw.encode("utf-8")) > maximum * 4):
                return None
            optional[field] = raw or None
        turns.append({"event_id": event_id, "order_key": order_key, "turn": turn["turn"], **optional})
    return json.dumps(turns, ensure_ascii=False, separators=(",", ":"))


def _validate_render_order_key(value: str, field: str) -> None:
    try:
        decoded = json.loads(value)
    except json.JSONDecodeError as exc:
        raise ValueError(f"render_manifest.{field} is invalid JSON") from exc
    if (
        not isinstance(decoded, list)
        or len(decoded) != 7
        or type(decoded[0]) is not int
        or any(not isinstance(item, str) for item in decoded[1:5])
        or type(decoded[5]) is not int
        or type(decoded[6]) is not int
    ):
        raise ValueError(f"render_manifest.{field} has invalid semantic order shape")


def _validate_hash_batch(value: object, *, field: str) -> tuple[str, ...]:
    if not isinstance(value, list) or len(value) > 1_000 or any(not _is_hash(item) for item in value):
        raise ValueError(f"{field} must contain at most 1000 lowercase SHA-256 values")
    if len(value) != len(set(value)):
        raise ValueError(f"{field} must not contain duplicates")
    return tuple(value)


def _validate_media_commit(params: dict) -> None:
    if not _is_hash(params["media_hash"]):
        raise ValueError("media_hash must be lowercase SHA-256 hex")
    state = params["state"]
    if state not in {"present", "missing", "corrupt", "deleted"}:
        raise ValueError("media state must be present, missing, corrupt, or deleted")
    mime_type = params["mime_type"]
    if mime_type is not None:
        params["mime_type"] = bounded_text(mime_type, "mime_type", 255)
    byte_size = params["byte_size"]
    if byte_size is not None and (type(byte_size) is not int or not 0 <= byte_size <= 64 * 1024 * 1024):
        raise ValueError("byte_size must be null or an integer from 0 through 67108864")
    thumb_hash = params.get("thumb_hash")
    if thumb_hash is not None and not _is_hash(thumb_hash):
        raise ValueError("thumb_hash must be lowercase SHA-256 hex")
    derived_from = params.get("derived_from")
    if derived_from is not None and not _is_hash(derived_from):
        raise ValueError("derived_from must be lowercase SHA-256 hex")
    for field in ("width", "height"):
        value = params.get(field)
        if value is not None and (type(value) is not int or not 1 <= value <= 100_000):
            raise ValueError(f"{field} must be null or an integer from 1 through 100000")
    object_path = params["object_path"]
    if object_path is not None:
        object_path = canonical_text(object_path, field="object_path", maximum_bytes=2_048)
        if Path(object_path).is_absolute() or ".." in Path(object_path).parts or params["media_hash"] not in object_path:
            raise ValueError("object_path must be a safe content-addressed relative path")
        params["object_path"] = object_path
    if state == "present" and (byte_size is None or object_path is None):
        raise ValueError("present media requires byte_size and object_path")
    if state == "missing" and (byte_size is not None or object_path is not None):
        raise ValueError("missing media cannot claim byte_size or object_path")
    refs = params["session_refs"]
    if not isinstance(refs, list) or len(refs) > 100:
        raise ValueError("session_refs must contain at most 100 rows")
    if state == "deleted" and refs:
        raise ValueError("deleted media cannot add session references")
    parsed_refs: list[dict[str, object]] = []
    keys: set[tuple[str, str | None, str]] = set()
    for item in refs:
        if not isinstance(item, dict) or set(item) != {"session_id", "envelope_id", "ref_key"}:
            raise ValueError("session ref has invalid fields")
        session_id = _canonical_uuid(item["session_id"], "session ref session_id")
        envelope = item["envelope_id"]
        if envelope is not None and not _is_hash(envelope):
            raise ValueError("session ref envelope_id must be lowercase SHA-256 hex or null")
        ref_key = bounded_text(item["ref_key"], "session ref ref_key", 255)
        key = (str(session_id), envelope, ref_key)
        if key in keys:
            raise ValueError("session_refs must not contain duplicates")
        keys.add(key)
        parsed_refs.append({"session_id": session_id, "envelope_id": envelope, "ref_key": ref_key})
    params["session_refs"] = tuple(parsed_refs)
    params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")


_PROJECTOR_RE = re.compile(r"[a-z0-9][a-z0-9_.-]{0,63}\Z")


def _projector_name(value: object) -> str:
    if not isinstance(value, str) or _PROJECTOR_RE.fullmatch(value) is None:
        raise ValueError("projector must be canonical lowercase ASCII")
    return value


def _revision(value: object, field: str) -> int:
    if type(value) is not int or not 0 <= value < 1 << 63:
        raise ValueError(f"{field} must be a non-negative signed 64-bit integer")
    return value


def _validate_projector_identity(value: dict) -> dict:
    return {
        "projector": _projector_name(value["projector"]),
        "session_id": _canonical_uuid(value["session_id"], "session_id"),
    }


_HEARTBEAT_FIELDS = {
    "device_id",
    "received_at",
    "version",
    "last_ship_at",
    "last_ship_attempt_at",
    "last_ship_result",
    "last_ship_latency_ms",
    "last_ship_http_status",
    "spool_pending",
    "spool_dead",
    "parse_errors_1h",
    "ship_attempts_1h",
    "ship_successes_1h",
    "ship_rate_limited_1h",
    "ship_server_errors_1h",
    "ship_payload_rejections_1h",
    "ship_payload_too_large_1h",
    "ship_retryable_client_errors_1h",
    "ship_connect_errors_1h",
    "ship_latency_p50_ms_1h",
    "ship_latency_p95_ms_1h",
    "disk_free_bytes",
    "is_offline",
    "raw_json",
    "sessions_digest",
    "sessions_sequence",
}
_HEARTBEAT_REQUIRED_INTEGER_FIELDS = {
    "spool_pending",
    "spool_dead",
    "parse_errors_1h",
    "ship_attempts_1h",
    "ship_successes_1h",
    "ship_rate_limited_1h",
    "ship_server_errors_1h",
    "ship_payload_rejections_1h",
    "ship_payload_too_large_1h",
    "ship_retryable_client_errors_1h",
    "ship_connect_errors_1h",
    "disk_free_bytes",
}
_HEARTBEAT_OPTIONAL_INTEGER_FIELDS = {
    "last_ship_latency_ms",
    "last_ship_http_status",
    "ship_latency_p50_ms_1h",
    "ship_latency_p95_ms_1h",
    "sessions_sequence",
}
_MANAGED_LEASE_FIELDS = {
    "session_id",
    "provider",
    "machine_id",
    "sequence",
    "state",
    "bridge_status",
    "thread_subscription_status",
    "observed_at",
    "lease_ttl_ms",
}
_LOCAL_LAUNCH_FIELDS = {
    "owner_id",
    "git_repo",
    "git_branch",
    "started_at",
    "expires_at",
    "plan",
}
_LOCAL_LAUNCH_PLAN_FIELDS = {
    "session_id",
    "provider",
    "provider_session_id",
    "device_id",
    "cwd",
    "project",
    "display_name",
    "managed_session_name",
    "permission_mode",
    "launch_actor",
    "launch_surface",
    "environment",
    "origin_kind",
    "hidden_from_default_timeline",
    "managed_transport",
    "attach_command",
    "provider_config",
}
_LOCAL_LAUNCH_OUTCOME_FIELDS = {
    "session_id",
    "run_id",
    "owner_id",
    "device_id",
    "state",
    "error_code",
    "error_message",
    "observed_at",
}
_LOCAL_RESUME_FIELDS = {
    "owner_id",
    "session_id",
    "provider",
    "provider_thread_id",
    "device_id",
    "cwd",
    "launch_actor",
    "launch_surface",
    "environment",
    "origin_kind",
    "hidden_from_default_timeline",
    "resume_attempt_id",
    "started_at",
    "expires_at",
}
_INTERACTION_REGISTRATION_FIELDS = {
    "session_id",
    "runtime_key",
    "provider",
    "device_id",
    "source",
    "reply_transport",
    "provider_request_id",
    "request_key",
    "kind",
    "tool_name",
    "title",
    "summary",
    "request_payload",
    "can_respond",
    "occurred_at",
    "expires_at",
    "single_active",
}
_INPUT_RECEIPT_FIELDS = {
    "owner_id",
    "session_id",
    "provider",
    "text",
    "intent",
    "status",
    "client_request_id",
    "payload_digest",
    "device_id",
    "thread_id",
    "archive_session_input_id",
    "control_command_id",
    "delivery_request_id",
    "enqueue_archive_projection",
    "error",
    "expires_at",
}
_INPUT_ATTACHMENT_FIELDS = {
    "id",
    "input_receipt_id",
    "owner_id",
    "session_id",
    "mime_type",
    "byte_size",
    "sha256",
    "blob_path",
    "original_filename",
    "original_byte_size",
    "expires_at",
}


def _validate_input_attachment(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _INPUT_ATTACHMENT_FIELDS:
        raise ValueError("attachment has invalid fields")
    result = dict(value)
    for field in ("id", "input_receipt_id", "session_id"):
        if not _is_canonical_uuid(result[field]):
            raise ValueError(f"attachment.{field} must be a canonical UUID")
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("attachment.owner_id must be a positive integer")
    if not _is_string(result["mime_type"], maximum=64):
        raise ValueError("attachment.mime_type must contain 1 to 64 characters")
    if type(result["byte_size"]) is not int or not 0 < result["byte_size"] <= 2 * 1024 * 1024:
        raise ValueError("attachment.byte_size must be between 1 byte and 2 MiB")
    sha256 = result["sha256"]
    if not isinstance(sha256, str) or len(sha256) != 64 or any(ch not in "0123456789abcdef" for ch in sha256):
        raise ValueError("attachment.sha256 must be lowercase hex")
    if not _is_string(result["blob_path"], maximum=1024) or result["blob_path"].startswith(("/", "..")):
        raise ValueError("attachment.blob_path must be a safe relative path")
    filename = result["original_filename"]
    if filename is not None and (not isinstance(filename, str) or not filename or len(filename) > 255):
        raise ValueError("attachment.original_filename must be null or contain 1 to 255 characters")
    original_size = result["original_byte_size"]
    if original_size is not None and (type(original_size) is not int or original_size < 0):
        raise ValueError("attachment.original_byte_size must be a non-negative integer or null")
    result["expires_at"] = _parse_datetime(result["expires_at"], "attachment.expires_at")
    return result


def _validate_input_receipt(value: object) -> dict:
    if isinstance(value, dict) and "payload_digest" not in value:
        value = {**value, "payload_digest": None}
    if not isinstance(value, dict) or set(value) != _INPUT_RECEIPT_FIELDS:
        raise ValueError("receipt has invalid fields")
    result = dict(value)
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("receipt.owner_id must be a positive integer")
    if not _is_canonical_uuid(result["session_id"]):
        raise ValueError("receipt.session_id must be a canonical UUID")
    if not _is_string(result["provider"], maximum=64):
        raise ValueError("receipt.provider must contain 1 to 64 characters")
    if not isinstance(result["text"], str) or len(result["text"].encode("utf-8")) > 512 * 1024:
        raise ValueError("receipt.text must be at most 512 KiB")
    for field, maximum in (("intent", 32), ("status", 32)):
        if not _is_string(result[field], maximum=maximum):
            raise ValueError(f"receipt.{field} must contain 1 to {maximum} characters")
    for field, maximum in (
        ("client_request_id", 255),
        ("device_id", 255),
        ("control_command_id", 96),
        ("delivery_request_id", 64),
    ):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"receipt.{field} must be null or contain 1 to {maximum} characters")
    digest = result["payload_digest"]
    if digest is not None and (not isinstance(digest, str) or len(digest) != 64 or any(ch not in "0123456789abcdef" for ch in digest)):
        raise ValueError("receipt.payload_digest must be null or lowercase sha256")
    thread_id = result["thread_id"]
    if thread_id is not None and not _is_canonical_uuid(thread_id):
        raise ValueError("receipt.thread_id must be a canonical UUID or null")
    archive_id = result["archive_session_input_id"]
    if archive_id is not None and (type(archive_id) is not int or archive_id <= 0):
        raise ValueError("receipt.archive_session_input_id must be a positive integer or null")
    if type(result["enqueue_archive_projection"]) is not bool:
        raise ValueError("receipt.enqueue_archive_projection must be a boolean")
    if result["error"] is not None and not isinstance(result["error"], dict):
        raise ValueError("receipt.error must be an object or null")
    if result["expires_at"] is not None:
        result["expires_at"] = _parse_datetime(result["expires_at"], "receipt.expires_at")
    return result


def _validate_local_launch_rpc(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _LOCAL_LAUNCH_FIELDS:
        raise ValueError("local launch has invalid fields")
    result = dict(value)
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("local launch.owner_id must be a positive integer")
    for field, maximum in (("git_repo", 500), ("git_branch", 255)):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"local launch.{field} must be null or contain 1 to {maximum} characters")
    result["started_at"] = _parse_datetime(result["started_at"], "local launch.started_at")
    result["expires_at"] = _parse_datetime(result["expires_at"], "local launch.expires_at")
    if result["expires_at"] <= result["started_at"]:
        raise ValueError("local launch.expires_at must be later than started_at")
    plan = result["plan"]
    required_plan_fields = _LOCAL_LAUNCH_PLAN_FIELDS - {
        "environment",
        "origin_kind",
        "hidden_from_default_timeline",
    }
    if not isinstance(plan, dict) or not required_plan_fields.issubset(plan) or set(plan) - _LOCAL_LAUNCH_PLAN_FIELDS:
        raise ValueError("local launch.plan has invalid fields")
    plan = dict(plan)
    plan.setdefault("environment", "development")
    plan.setdefault("origin_kind", None)
    plan.setdefault("hidden_from_default_timeline", int(plan["origin_kind"] in {"hatch_automation", "test_or_canary"}))
    if plan["origin_kind"] in {"hatch_automation", "test_or_canary"} or plan.get("launch_actor") == "automation":
        plan["hidden_from_default_timeline"] = 1
    if not _is_canonical_uuid(plan["session_id"]):
        raise ValueError("local launch.plan.session_id must be a canonical UUID")
    for field, maximum in (
        ("provider", 64),
        ("device_id", 255),
        ("cwd", 4096),
        ("project", 255),
        ("display_name", 255),
        ("managed_session_name", 255),
        ("permission_mode", 32),
        ("environment", 32),
        ("managed_transport", 64),
    ):
        if not _is_string(plan[field], maximum=maximum):
            raise ValueError(f"local launch.plan.{field} must contain 1 to {maximum} characters")
    # attach_command is a required string. Empty means "no host reattach command"
    # (valid for Cursor Helm / Antigravity). Non-empty values are bounded.
    attach_command = plan["attach_command"]
    if not isinstance(attach_command, str) or len(attach_command) > 4096:
        raise ValueError("local launch.plan.attach_command must be a string of at most 4096 characters")
    for field, maximum in (
        ("provider_session_id", 512),
        ("launch_actor", 32),
        ("launch_surface", 32),
        ("origin_kind", 64),
    ):
        raw = plan[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"local launch.plan.{field} must be null or contain 1 to {maximum} characters")
    if type(plan["hidden_from_default_timeline"]) is not int or plan["hidden_from_default_timeline"] not in (0, 1):
        raise ValueError("local launch.plan.hidden_from_default_timeline must be 0 or 1")
    provider_config = plan["provider_config"]
    if provider_config is not None and not isinstance(provider_config, dict):
        raise ValueError("local launch.plan.provider_config must be an object or null")
    result["plan"] = plan
    return result


def _validate_local_resume_rpc(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _LOCAL_RESUME_FIELDS:
        raise ValueError("local resume has invalid fields")
    result = dict(value)
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("local resume.owner_id must be a positive integer")
    for field in ("session_id", "resume_attempt_id"):
        if not _is_canonical_uuid(result[field]):
            raise ValueError(f"local resume.{field} must be a canonical UUID")
    for field, maximum in (
        ("provider", 64),
        ("provider_thread_id", 512),
        ("device_id", 255),
        ("cwd", 4096),
        ("environment", 32),
    ):
        if not _is_string(result[field], maximum=maximum):
            raise ValueError(f"local resume.{field} must contain 1 to {maximum} characters")
    for field, maximum in (("launch_actor", 32), ("launch_surface", 32), ("origin_kind", 64)):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"local resume.{field} must be null or contain 1 to {maximum} characters")
    if type(result["hidden_from_default_timeline"]) is not int or result["hidden_from_default_timeline"] not in (0, 1):
        raise ValueError("local resume.hidden_from_default_timeline must be 0 or 1")
    if result["origin_kind"] in {"hatch_automation", "test_or_canary"} or result["launch_actor"] == "automation":
        result["hidden_from_default_timeline"] = 1
    result["started_at"] = _parse_datetime(result["started_at"], "local resume.started_at")
    result["expires_at"] = _parse_datetime(result["expires_at"], "local resume.expires_at")
    if result["expires_at"] <= result["started_at"]:
        raise ValueError("local resume.expires_at must be later than started_at")
    return result


def _validate_local_launch_outcome_rpc(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _LOCAL_LAUNCH_OUTCOME_FIELDS:
        raise ValueError("local launch outcome has invalid fields")
    result = dict(value)
    for field in ("session_id", "run_id"):
        if not _is_canonical_uuid(result[field]):
            raise ValueError(f"local launch outcome.{field} must be a canonical UUID")
    if type(result["owner_id"]) is not int or result["owner_id"] <= 0:
        raise ValueError("local launch outcome.owner_id must be a positive integer")
    if not _is_string(result["device_id"], maximum=255):
        raise ValueError("local launch outcome.device_id must contain 1 to 255 characters")
    if result["state"] not in {"adopted", "failed"}:
        raise ValueError("local launch outcome.state must be adopted or failed")
    for field, maximum in (("error_code", 64), ("error_message", 2000)):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw.strip() or len(raw) > maximum):
            raise ValueError(f"local launch outcome.{field} must be null or contain 1 to {maximum} characters")
    if result["state"] == "adopted" and (result["error_code"] is not None or result["error_message"] is not None):
        raise ValueError("adopted local launch outcome cannot carry an error")
    result["observed_at"] = _parse_datetime(result["observed_at"], "local launch outcome.observed_at")
    return result


def _validate_interaction_registration(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _INTERACTION_REGISTRATION_FIELDS:
        raise ValueError("interaction has invalid fields")
    result = dict(value)
    if not _is_canonical_uuid(result["session_id"]):
        raise ValueError("interaction.session_id must be a canonical UUID")
    for field, maximum in (
        ("runtime_key", 255),
        ("provider", 64),
        ("request_key", 255),
        ("kind", 64),
    ):
        if not _is_string(result[field], maximum=maximum):
            raise ValueError(f"interaction.{field} must contain 1 to {maximum} characters")
    for field, maximum in (
        ("device_id", 255),
        ("source", 64),
        ("reply_transport", 64),
        ("provider_request_id", 255),
        ("tool_name", 128),
        ("title", 160),
        ("summary", 256),
    ):
        raw = result[field]
        if raw is not None and (not isinstance(raw, str) or not raw or len(raw) > maximum):
            raise ValueError(f"interaction.{field} must be null or contain 1 to {maximum} characters")
    if not isinstance(result["request_payload"], dict):
        raise ValueError("interaction.request_payload must be an object")
    if len(str(result["request_payload"]).encode("utf-8")) > 512 * 1024:
        raise ValueError("interaction.request_payload is too large")
    for field in ("can_respond", "single_active"):
        if type(result[field]) is not bool:
            raise ValueError(f"interaction.{field} must be a boolean")
    result["occurred_at"] = _parse_datetime(result["occurred_at"], "interaction.occurred_at")
    if result["expires_at"] is not None:
        result["expires_at"] = _parse_datetime(result["expires_at"], "interaction.expires_at")
    if result["kind"] == "permission_prompt":
        contracts = {
            "claude": ("claude_permission_gate", "claude_pretooluse_pull"),
            "cursor": ("cursor_permission_gate", "cursor_permission_poll"),
        }
        contract = contracts.get(result["provider"])
        if contract is None:
            raise ValueError("permission_prompt provider is unsupported")
        if (result["source"], result["reply_transport"]) != contract:
            raise ValueError("permission_prompt source/transport does not match provider")
        if result["expires_at"] is None:
            raise ValueError("permission_prompt expires_at is required")
    return result


def _validate_heartbeat_stamp(value: dict) -> dict:
    if set(value) != _HEARTBEAT_FIELDS:
        raise ValueError("heartbeat has invalid fields")
    result = dict(value)
    if not _is_string(result["device_id"], maximum=255):
        raise ValueError("heartbeat.device_id must contain 1 to 255 characters")
    result["received_at"] = _parse_datetime(result["received_at"], "heartbeat.received_at")
    for field in ("last_ship_at", "last_ship_attempt_at"):
        if result[field] is not None:
            result[field] = _parse_datetime(result[field], f"heartbeat.{field}")
    for field in _HEARTBEAT_REQUIRED_INTEGER_FIELDS:
        if type(result[field]) is not int or result[field] < 0:
            raise ValueError(f"heartbeat.{field} must be a non-negative integer")
    for field in _HEARTBEAT_OPTIONAL_INTEGER_FIELDS:
        if result[field] is not None and (type(result[field]) is not int or result[field] < 0):
            raise ValueError(f"heartbeat.{field} must be a non-negative integer or null")
    if type(result["is_offline"]) is not int or result["is_offline"] not in (0, 1):
        raise ValueError("heartbeat.is_offline must be 0 or 1")
    for field, maximum in (("version", 50), ("last_ship_result", 64), ("sessions_digest", 128)):
        if result[field] is not None and (not isinstance(result[field], str) or not result[field] or len(result[field]) > maximum):
            raise ValueError(f"heartbeat.{field} must be null or contain 1 to {maximum} characters")
    if result["raw_json"] is not None and (not isinstance(result["raw_json"], str) or len(result["raw_json"].encode("utf-8")) > 512 * 1024):
        raise ValueError("heartbeat.raw_json must be null or at most 512 KiB")
    return result


def _validate_managed_lease(value: object) -> dict:
    if not isinstance(value, dict) or set(value) != _MANAGED_LEASE_FIELDS:
        raise ValueError("managed lease has invalid fields")
    result = dict(value)
    session_id = result["session_id"]
    try:
        parsed_session_id = uuid.UUID(session_id) if isinstance(session_id, str) else None
    except ValueError:
        parsed_session_id = None
    if parsed_session_id is None or str(parsed_session_id) != session_id:
        raise ValueError("managed lease session_id must be a canonical UUID")
    result["session_id"] = parsed_session_id
    for field, maximum, nullable in (
        ("provider", 64, False),
        ("machine_id", 255, True),
        ("state", 32, False),
        ("bridge_status", 64, True),
        ("thread_subscription_status", 64, True),
    ):
        raw = result[field]
        if raw is None and nullable:
            continue
        if not isinstance(raw, str) or not raw or len(raw) > maximum:
            suffix = " or null" if nullable else ""
            raise ValueError(f"managed lease {field} must contain 1 to {maximum} characters{suffix}")
    if type(result["sequence"]) is not int or result["sequence"] < 0:
        raise ValueError("managed lease sequence must be a non-negative integer")
    if type(result["lease_ttl_ms"]) is not int or not 1 <= result["lease_ttl_ms"] <= 3_600_000:
        raise ValueError("managed lease lease_ttl_ms must be an integer from 1 through 3600000")
    if result["observed_at"] is not None:
        result["observed_at"] = _parse_datetime(result["observed_at"], "managed lease observed_at")
    return result


def _validate_control_command_result(value: object) -> dict:
    if not isinstance(value, dict):
        raise ValueError("message must be an object")
    allowed = {"type", "command_id", "ok", "result", "error", "session_id"}
    if not set(value).issubset(allowed):
        raise ValueError("message has invalid fields")
    command_id = value.get("command_id")
    if not _is_string(command_id, maximum=96):
        raise ValueError("message.command_id must contain 1 to 96 characters")
    if type(value.get("ok")) is not bool:
        raise ValueError("message.ok must be a boolean")
    message_type = value.get("type")
    if message_type is not None and message_type != "command_result":
        raise ValueError("message.type must be command_result or null")
    for field in ("result", "error"):
        if value.get(field) is not None and not isinstance(value[field], dict):
            raise ValueError(f"message.{field} must be an object or null")
    session_id = value.get("session_id")
    if session_id is not None and (not isinstance(session_id, str) or len(session_id) > 64):
        raise ValueError("message.session_id must be a string of at most 64 characters or null")
    return {
        "type": "command_result",
        "command_id": command_id,
        "ok": value["ok"],
        "result": dict(value.get("result") or {}),
        "error": dict(value.get("error") or {}),
        "session_id": session_id,
    }


_LOWER_SHA256 = re.compile(r"[0-9a-f]{64}")


def _is_hash(value: object) -> bool:
    # A regex rather than a per-character generator: commit validation checks
    # every record hash on catalogd's event loop, about 1.2 ms per envelope.
    return isinstance(value, str) and _LOWER_SHA256.fullmatch(value) is not None


def _proof_hash(value: object, field: str) -> str:
    if not _is_hash(value):
        raise ValueError(f"{field} must be lowercase SHA-256 hex")
    return str(value)


def _bounded_count(value: object, field: str) -> int:
    if type(value) is not int or not 0 <= value <= 1_000_000_000:
        raise ValueError(f"{field} must be an integer from 0 through 1000000000")
    return value


def _is_string(value: object, *, maximum: int) -> bool:
    return isinstance(value, str) and bool(value) and len(value) <= maximum


def _is_canonical_uuid(value: object) -> bool:
    try:
        parsed = uuid.UUID(value) if isinstance(value, str) else None
    except ValueError:
        return False
    return parsed is not None and str(parsed) == value


def _parse_datetime(value: object, field: str) -> datetime:
    if not isinstance(value, str):
        raise ValueError(f"{field} must be an ISO-8601 UTC datetime string")
    try:
        parsed = datetime.fromisoformat(value)
    except ValueError as exc:
        raise ValueError(f"{field} must be an ISO-8601 UTC datetime string") from exc
    if parsed.tzinfo is None or parsed.utcoffset() is None:
        raise ValueError(f"{field} must include a UTC offset")
    return parsed.astimezone(UTC)
