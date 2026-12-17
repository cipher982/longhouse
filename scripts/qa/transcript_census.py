#!/usr/bin/env python3
"""Census of provider transcript shapes, checked against the shape catalog.

Providers publish no list of what their terminal renders. The only way to
notice a new, changed or vanished transcript line is to fingerprint what they
write and compare it with what we have catalogued. A shape is the provider
plus the entrypoint plus the full discriminator path (`system/turn_duration`,
`attachment/hook_success`, `event_msg/item_completed/CommandExecution`),
never just the top-level type, and each shape carries the set of keys the
provider has ever written on it, so a renamed or dropped field under a known
discriminator is a finding, not a silently ignored line.

    transcript_census.py census  --provider claude PATH [PATH ...]
        Fingerprint transcripts (files or directories) and print the census.
    transcript_census.py check   --provider claude PATH [PATH ...]
        Exit 1 if any observed shape is not classified in the catalog, if a
        shape lacks a key the parser requires (`required_keys`), or if a
        shape carries a key the catalog has never seen.
        With `--accept-new-keys FILE`, a new key on a classified shape is not
        a failure: those shapes are written to FILE for `accept`. The nightly
        does this, and its bump commit records them with the pin that moved,
        so a vendor adding a field does not hold the nightly red until someone
        seeds it. An unclassified shape or a missing required key still fails.
    transcript_census.py accept  --provider claude FILE [FILE ...]
        Record the shapes `check --accept-new-keys` wrote, as `seed` would.
        Refuses a shape the catalog does not classify.
    transcript_census.py seed    --provider claude PATH [PATH ...]
        Add every unseen shape to the catalog as `unclassified`, widen each
        shape's key set and version range. Rows and keys are never removed;
        `required_keys` is maintained by hand from what the parser reads.
    transcript_census.py vectors [--write]
        Check (or rewrite) `schemas/transcript-shape-vectors.json`: the shape,
        version and verdict this file gives each line of the repo's
        transcript fixtures, which the Runtime Host's Rust port of the shapers
        (`runtime-host/crates/longhouse-runtime/src/shape_canary.rs`) must
        reproduce.

The catalog lives in `schemas/transcript_shapes/<provider>.json` and is
append-only: `first_seen_version` and `last_seen_version` make it the
longitudinal record of which harness added which display feature when.

A parser that dispatches on each content block handles every combination of
the blocks it has an arm for, and a row per combination cannot keep up with
that: four block types are fifteen shapes. So a catalog may also declare
`families`. A family gives one entry per segment of the shape path, either a
literal or the names that segment may hold, and a shape belongs to it when
every `+`-joined name in every segment is listed. Its row is the union of
what those names carry (`keys`, `required_keys`), merged with the shape's own
row when it has one. A name with no `keys` has never been observed, so a
shape that uses it has no baseline to compare new keys against. One entry
per parser arm therefore classifies every shape the arms can produce, and a
block type the parser has no arm for still makes its shape unclassified.
"""

from __future__ import annotations

import argparse
import functools
import importlib.util
import json
import sqlite3
import sys
from collections import defaultdict
from collections.abc import Iterator
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
CATALOG_DIR = REPO_ROOT / "schemas" / "transcript_shapes"
VECTORS_PATH = REPO_ROOT / "schemas" / "transcript-shape-vectors.json"
# Transcript fixtures in each provider's own JSONL, read by `vectors`. These are
# the providers whose lines the Runtime Host classifies as it ingests them.
VECTOR_FIXTURES = {
    "claude": (
        "engine/tests/fixtures/golden/claude",
        "engine/tests/fixtures/adversarial/claude",
        "server/tests/integration/fixtures/1dd6c481-7d7b-498a-b492-c33c917889b9.jsonl",
        "server/tests/integration/fixtures/9f0c3c8e-0b6e-4c2d-9b93-5ab2ebf3e101.jsonl",
        "server/tests_lite/fixtures/provider_interactions",
        "tests/fixtures/tool-parity/claude-multi-tool-reordered-results.jsonl",
    ),
    "codex": (
        "engine/tests/fixtures/golden/codex",
        "engine/tests/fixtures/adversarial/codex",
        "server/tests/integration/fixtures/019a4bea-3f39-7fe1-b132-6c14579e806c.jsonl",
        "tests/fixtures/tool-parity/codex-multi-call-empty-and-reordered.jsonl",
    ),
    "pi": ("engine/tests/fixtures/golden/pi",),
    "omp": (
        "engine/tests/fixtures/golden/omp",
        "server/tests_lite/fixtures/omp_background_result/omp-background-job-result.jsonl",
    ),
}
SUPPORTED_PROVIDERS = (
    "claude",
    "codex",
    "cursor",
    "antigravity",
    "opencode",
    "pi",
    "omp",
)
_CURSOR_CONTEXT_MARKERS = (
    "<user_info>",
    "<agent_transcripts>",
    "<rules>",
    "<system_reminder>",
    "<attached_files>",
    "<system_notification>",
)


def _sorted_keys(obj: object) -> list[str]:
    return sorted(obj.keys()) if isinstance(obj, dict) else []


def _nested_keys(obj: object, prefix: str) -> list[str]:
    """`prefix.key` for each key of a nested object the parser reads into."""
    return [f"{prefix}.{key}" for key in _sorted_keys(obj)]


def _version_key(value: str) -> tuple:
    """Order CLI versions, a prerelease (`0.163.0-alpha.5`) before its release.

    Numeric and non-numeric parts are tagged so two versions always compare:
    providers ship prerelease tags, and a census can see both kinds at once.
    """

    def parts(text: str) -> tuple:
        return tuple(
            (0, int(part)) if part.isdigit() else (1, part) for part in text.split(".")
        )

    core, _, prerelease = value.partition("-")
    return parts(core), 0 if prerelease else 1, parts(prerelease) if prerelease else ()


def claude_shape(entry: dict) -> tuple[str, list[str], str | None, str | None]:
    """(shape, keys, version, entrypoint) for one Claude Code JSONL line."""
    kind = str(entry.get("type", "?"))
    version = entry.get("version") if isinstance(entry.get("version"), str) else None
    entrypoint = (
        entry.get("entrypoint") if isinstance(entry.get("entrypoint"), str) else None
    )
    if kind == "system":
        keys = _sorted_keys(entry) + _nested_keys(
            entry.get("compactMetadata"), "compactMetadata"
        )
        return f"system/{entry.get('subtype', '?')}", keys, version, entrypoint
    if kind == "attachment":
        att = entry.get("attachment") or {}
        # A hook's reason moved inside `blockingError` (Claude 2.1.3xx) and
        # steers went missing for weeks: nested keys make such a move a new shape.
        return (
            f"attachment/{att.get('type', '?')}",
            _sorted_keys(att) + _nested_keys(att.get("blockingError"), "blockingError"),
            version,
            entrypoint,
        )
    if kind in ("assistant", "user"):
        msg = entry.get("message") or {}
        content = msg.get("content")
        block_types: set[str] = set()
        if isinstance(content, list):
            block_types.update(
                str(block.get("type", "?"))
                for block in content
                if isinstance(block, dict)
            )
        elif isinstance(content, str):
            block_types.add("string")
        if kind == "user" and entry.get("isCompactSummary"):
            block_types.add("compact_summary")
        if kind == "user" and entry.get("isMeta"):
            block_types.add("meta")
        origin = entry.get("origin")
        if (
            kind == "user"
            and isinstance(origin, dict)
            and isinstance(origin.get("kind"), str)
        ):
            block_types.add(f"origin_{origin['kind'].replace('-', '_')}")
        keys = _sorted_keys(entry)
        if isinstance(origin, dict):
            keys += _nested_keys(origin, "origin")
        if kind == "assistant":
            keys = keys + ["usage." + key for key in _sorted_keys(msg.get("usage"))]
        return (
            f"{kind}/" + "+".join(sorted(block_types) or ["?"]),
            keys,
            version,
            entrypoint,
        )
    return kind, _sorted_keys(entry), version, entrypoint


def _full_envelope(text: str, opening: str, closing: str) -> bool:
    value = text.strip()
    return (
        value.startswith(opening)
        and value.endswith(closing)
        and bool(value[len(opening) : -len(closing)].strip())
    )


def codex_provider_system_text(text: str) -> bool:
    value = text.strip()
    if value.startswith("<codex_internal_context"):
        suffix = value[len("<codex_internal_context") :]
        if suffix and suffix[0] in " \t\r\n>":
            opening_end = value.find(">")
            if opening_end >= 0 and _full_envelope(
                value, value[: opening_end + 1], "</codex_internal_context>"
            ):
                return True
    if (
        value.startswith("# AGENTS.md instructions")
        and "<INSTRUCTIONS>" in value
        and value.endswith("</INSTRUCTIONS>")
    ):
        return True
    return any(
        _full_envelope(value, opening, closing)
        for opening, closing in (
            ("<environment_context>", "</environment_context>"),
            ("<permissions instructions>", "</permissions instructions>"),
            ("<collaboration_mode>", "</collaboration_mode>"),
            ("<turn_aborted>", "</turn_aborted>"),
        )
    )


def codex_shape(entry: dict) -> tuple[str, list[str], str | None, str | None]:
    """(shape, keys, version, entrypoint) for one Codex rollout line."""
    kind = str(entry.get("type", "?"))
    payload = entry.get("payload") or {}
    version = None
    entrypoint = None
    if kind == "session_meta" and isinstance(payload, dict):
        version = (
            payload.get("cli_version")
            if isinstance(payload.get("cli_version"), str)
            else None
        )
        entrypoint = (
            payload.get("originator")
            if isinstance(payload.get("originator"), str)
            else None
        )
    if kind == "event_msg" and isinstance(payload, dict):
        ptype = str(payload.get("type", "?"))
        shape = f"event_msg/{ptype}"
        keys = _sorted_keys(payload)
        if ptype == "item_completed":
            item = payload.get("item") or {}
            shape += "/" + str(item.get("type", "?"))
            keys = _sorted_keys(item)
        elif ptype == "token_count":
            info = payload.get("info") or {}
            if not info:
                # Rate-limit-only update (`info: null`): no usage to read, and
                # the parser skips it, so it is its own shape rather than a
                # token_count missing the keys the parser requires.
                return f"{shape}/rate_limits_only", keys, version, entrypoint
            keys += _nested_keys(info, "info") + _nested_keys(
                info.get("last_token_usage") if isinstance(info, dict) else None,
                "info.last_token_usage",
            )
        return shape, keys, version, entrypoint
    if kind == "response_item" and isinstance(payload, dict):
        role = payload.get("role")
        shape = f"response_item/{payload.get('type', '?')}" + (
            f"/{role}" if role else ""
        )
        keys = _sorted_keys(payload)
        if role == "user" and payload.get("type") == "message":
            content = payload.get("content")
            if isinstance(content, list) and any(
                isinstance(item, dict)
                and item.get("type") == "input_text"
                and isinstance(item.get("text"), str)
                and codex_provider_system_text(item["text"])
                for item in content
            ):
                shape += "/provider_system"
                keys += [
                    f"content[].{key}"
                    for item in content
                    if isinstance(item, dict)
                    for key in _sorted_keys(item)
                ]
        return shape, keys, version, entrypoint
    if kind == "turn_context" and isinstance(payload, dict):
        settings = (
            (payload.get("collaboration_mode") or {}).get("settings")
            if isinstance(payload.get("collaboration_mode"), dict)
            else None
        )
        return (
            kind,
            _sorted_keys(payload)
            + _nested_keys(settings, "collaboration_mode.settings"),
            version,
            entrypoint,
        )
    return kind, _sorted_keys(payload) or _sorted_keys(entry), version, entrypoint


def _cursor_store_shape(
    entry: dict, kind: str
) -> tuple[str, list[str], str | None, str | None]:
    """A row of Cursor's `store.db`: the root metadata, the root blob, or a message."""
    if kind == "meta":
        keys = [key for key in _sorted_keys(entry) if not key.startswith("_census_")]
        return f"store/meta/{entry.get('_census_meta_key', '?')}", keys, None, None
    if kind == "root":
        if entry.get("_census_empty"):
            # A zero-byte root (its id is the empty-input SHA-256): a
            # conversation with no messages, which both readers render as
            # nothing.
            return "store/root/empty", [], None, None
        return "store/root", list(entry.get("_census_fields") or []), None, None
    content = entry.get("content")
    block_types: set[str] = set()
    keys = [key for key in _sorted_keys(entry) if not key.startswith("_census_")]
    if isinstance(content, list):
        # `?` is a message with no blocks, which the readers render as nothing.
        # A block with no type is something else: neither reader has an arm
        # for it.
        block_types.update(
            str(block.get("type", "untyped"))
            for block in content
            if isinstance(block, dict)
        )
        keys += [
            f"content[].{key}"
            for block in content
            if isinstance(block, dict)
            for key in _sorted_keys(block)
        ]
    elif isinstance(content, str):
        block_types.add("string")
    return (
        f"store/{entry.get('role') or '?'}/" + "+".join(sorted(block_types) or ["?"]),
        keys,
        None,
        None,
    )


def cursor_shape(entry: dict) -> tuple[str, list[str], str | None, str | None]:
    """Name a Cursor line by the precedence the engine parses it by.

    A store row is named by `_cursor_store_shape`. A projection line that
    carries a `role` is a Cursor message whatever else it carries, `type`
    included (`extract_events` hands it to `extract_cursor_events`). Without a
    `role` the engine goes by `type`: a line with a `message` is parsed as a
    message of that type, through the path Claude's lines take and not
    Cursor's, so it is named apart (`type/assistant/text`); any other line is
    a lifecycle record such as `turn_ended` (`event/turn_ended`).
    """
    store_kind = entry.get("_census_store")
    if isinstance(store_kind, str):
        return _cursor_store_shape(entry, store_kind)
    message = entry.get("message")
    typed = None
    if not isinstance(entry.get("role"), str) and isinstance(entry.get("type"), str):
        keys = [key for key in _sorted_keys(entry) if not key.startswith("_census_")]
        if not isinstance(message, dict):
            return f"event/{entry['type']}", keys, None, None
        # As the engine does: a `message` line takes its role from the message.
        typed = (
            str(message.get("role") or "?")
            if entry["type"] == "message"
            else entry["type"]
        )
    role = typed if typed is not None else str(entry.get("role") or "?")
    message = message or {}
    content = message.get("content") if isinstance(message, dict) else None
    block_types: set[str] = set()
    if isinstance(content, list):
        block_types.update(
            str(block.get("type", "?")) for block in content if isinstance(block, dict)
        )
    elif isinstance(content, str):
        block_types.add("string")
    if role == "user" and typed is None:
        text_values = []
        if isinstance(content, str):
            text_values.append(content)
        elif isinstance(content, list):
            text_values.extend(
                block.get("text", "") for block in content if isinstance(block, dict)
            )
        combined = "\n".join(value for value in text_values if isinstance(value, str))
        if "<user_query>" in combined and "</user_query>" in combined:
            block_types.add("user_query")
        elif any(
            line.lstrip().startswith(marker)
            for line in combined.splitlines()
            for marker in _CURSOR_CONTEXT_MARKERS
        ):
            block_types.add("provider_context")
    keys = [key for key in _sorted_keys(entry) if not key.startswith("_census_")]
    keys += _nested_keys(message, "message")
    version = entry.get("version") if isinstance(entry.get("version"), str) else None
    entrypoint = (
        entry.get("entrypoint") if isinstance(entry.get("entrypoint"), str) else None
    )
    return (
        ("type/" if typed is not None else "")
        + f"{role}/"
        + "+".join(sorted(block_types) or ["?"]),
        keys,
        version,
        entrypoint,
    )


def antigravity_shape(entry: dict) -> tuple[str, list[str], str | None, str | None]:
    legacy = entry.get("_census_legacy_document") is True
    kind = str(entry.get("type", "?"))
    source = str(entry.get("source", "legacy" if legacy else "?"))
    keys = [key for key in _sorted_keys(entry) if not key.startswith("_census_")]
    version = entry.get("version") if isinstance(entry.get("version"), str) else None
    entrypoint = (
        entry.get("entrypoint") if isinstance(entry.get("entrypoint"), str) else None
    )
    return f"{source}/{kind}", keys, version, entrypoint


def opencode_shape(entry: dict) -> tuple[str, list[str], str | None, str | None]:
    part = entry.get("part") if isinstance(entry.get("part"), dict) else entry
    message = entry.get("message") if isinstance(entry.get("message"), dict) else {}
    part_type = str(part.get("type", entry.get("type", "?")))
    role = str(message.get("role") or entry.get("role") or "?")
    keys = [key for key in _sorted_keys(part) if not key.startswith("_census_")]
    keys += _nested_keys(message, "message")
    version = entry.get("version") if isinstance(entry.get("version"), str) else None
    return f"part/{part_type}/{role}", keys, version, None


def pi_shape(entry: dict) -> tuple[str, list[str], str | None, str | None]:
    if entry.get("type") != "message":
        return (
            str(entry.get("type", "?")),
            _sorted_keys(entry),
            entry.get("version") if isinstance(entry.get("version"), str) else None,
            None,
        )
    message = entry.get("message") if isinstance(entry.get("message"), dict) else {}
    role = str(message.get("role") or "?")
    content = message.get("content")
    block_types: set[str] = set()
    if isinstance(content, list):
        block_types.update(
            str(block.get("type", "?")) for block in content if isinstance(block, dict)
        )
    elif isinstance(content, str):
        block_types.add("string")
    keys = [key for key in _sorted_keys(entry) if not key.startswith("_census_")]
    keys += _nested_keys(message, "message")
    if isinstance(content, list):
        keys += [
            f"message.content[].{key}"
            for block in content
            if isinstance(block, dict)
            for key in _sorted_keys(block)
        ]
    usage = message.get("usage")
    if isinstance(usage, dict):
        keys += _nested_keys(usage, "message.usage")
    version = entry.get("version") if isinstance(entry.get("version"), str) else None
    return (
        f"message/{role}/" + "+".join(sorted(block_types) or ["?"]),
        keys,
        version,
        None,
    )


def omp_shape(entry: dict) -> tuple[str, list[str], str | None, str | None]:
    """OMP writes Pi's session format with more line types; its catalog is its own.

    Extension records (`custom`, `custom_message`) are named by their
    `customType` (`custom/tool_execution_start`), since each kind carries a
    different signal, and OMP's version is its `runtime.version`.
    """
    shape, keys, version, entrypoint = pi_shape(entry)
    runtime = entry.get("runtime")
    if version is None and isinstance(runtime, dict) and isinstance(runtime.get("version"), str):
        version = runtime["version"]
    custom_type = entry.get("customType")
    if entry.get("type") in ("custom", "custom_message") and isinstance(custom_type, str) and custom_type.strip():
        shape = f"{entry['type']}/{custom_type.strip().replace('/', '_')}"
    return shape, keys, version, entrypoint


SHAPERS = {
    "claude": claude_shape,
    "codex": codex_shape,
    "cursor": cursor_shape,
    "antigravity": antigravity_shape,
    "opencode": opencode_shape,
    "pi": pi_shape,
    "omp": omp_shape,
}


def _omp_session_header(path: Path) -> bool:
    """The engine's OMP rule (`omp_session::read_session_header`): the first
    record other than a title is the `session` header. Sibling ledgers under
    a session directory (`observation-pack/ledger.jsonl`) are not sessions."""
    try:
        with path.open("rb") as handle:
            for raw in handle:
                if not raw.strip():
                    continue
                try:
                    entry = json.loads(raw)
                except ValueError:
                    return False
                kind = entry.get("type") if isinstance(entry, dict) else None
                if kind == "title":
                    continue
                return kind == "session"
    except OSError:
        return False
    return False


def _is_session_file(provider: str, path: Path) -> bool:
    """A file a directory walk keeps: the engine's discovery predicate
    (`is_provider_session_file` in engine/src/discovery.rs), so the census
    reads what Longhouse ships and nothing beside it."""
    name = path.name
    if provider == "antigravity":
        # Not `transcript.jsonl`, a truncated mirror the engine never reads
        # (`canonical_transcript_hint`), nor the CLI's history or logs beside it.
        return name in {"transcript_full.jsonl", "logs.json"}
    if provider == "omp":
        return path.suffix == ".jsonl" and _omp_session_header(path)
    if provider == "claude" and name == "journal.jsonl":
        # A dynamic-workflow control ledger beside its agent transcripts.
        return not (path.parent.parent.name == "workflows" and path.parent.parent.parent.name == "subagents")
    return True


def iter_files(paths: list[str], provider: str) -> list[Path]:
    files: list[Path] = []
    for raw in paths:
        path = Path(raw).expanduser()
        if path.is_dir():
            found: list[Path] = []
            if provider == "opencode":
                found.extend(sorted(path.rglob("opencode.db")))
                found.extend(sorted(path.rglob("*.jsonl")))
            else:
                found.extend(sorted(path.rglob("*.jsonl")))
                if provider == "antigravity":
                    found.extend(sorted(path.rglob("logs.json")))
                if provider == "cursor":
                    found.extend(sorted(path.rglob("store.db")))
            files.extend(found_path for found_path in found if _is_session_file(provider, found_path))
        elif path.is_file():
            files.append(path)
    return files


@functools.cache
def _load_open_readonly():
    """The QA producers' one way to open a provider's SQLite store for reading.

    `zerg.qa.provider_sqlite` is loaded by path, not imported: this tool runs
    where the `zerg` package is not installed, beside a checkout that has the
    file. It reads through the write-ahead log, and reads the main file alone
    when a closed store sits in a directory that cannot be written. Loaded on
    first use, so the JSONL providers never need it.
    """
    path = REPO_ROOT / "server" / "zerg" / "qa" / "provider_sqlite.py"
    spec = importlib.util.spec_from_file_location("longhouse_provider_sqlite", path)
    if spec is None or spec.loader is None:
        raise ImportError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.open_readonly


def _open_sqlite_readonly(path: Path) -> sqlite3.Connection:
    return _load_open_readonly()(path)


def _protobuf_fields(data: bytes) -> tuple[list[str], list[bytes]] | None:
    """Field numbers and wire types of one protobuf message, and its field-1 values.

    Cursor's root blob lists the conversation's message blobs as field 1, each
    a 32-byte id, so the length of every field-1 value is part of the shape.
    The values themselves are returned beside the shape, never in it.
    """
    index = 0
    fields: set[str] = set()
    listed: list[bytes] = []

    def varint() -> int:
        nonlocal index
        value = shift = 0
        while True:
            byte = data[index]
            index += 1
            value |= (byte & 0x7F) << shift
            if not byte & 0x80:
                return value
            shift += 7
            if shift > 63:
                raise ValueError("varint is too long")

    try:
        while index < len(data):
            key = varint()
            number, wire = key >> 3, key & 0x07
            if wire == 0:
                varint()
            elif wire == 1:
                index += 8
            elif wire == 2:
                length = varint()
                if number == 1:
                    fields.add(f"field1.len{length}")
                    listed.append(data[index : index + length])
                index += length
            elif wire == 5:
                index += 4
            else:
                return None
            fields.add(f"field{number}.wire{wire}")
    except (IndexError, ValueError):
        return None
    return (sorted(fields), listed) if index == len(data) else None


def _cursor_meta_json(value: object) -> tuple[Any, str]:
    """Decode a `meta` value as the server's Cursor reader does, and say how it was written.

    cursor-agent writes the root metadata as hex-encoded JSON; the reader
    (`zerg.services.cursor_transcript._decode_meta_json`) also accepts plain
    JSON, so the census does too and records which it found.
    """
    raw = value.decode("utf-8", "replace") if isinstance(value, bytes) else str(value)
    try:
        return json.loads(bytes.fromhex(raw).decode("utf-8")), "hex"
    except (ValueError, UnicodeDecodeError):
        try:
            return json.loads(raw), "json"
        except ValueError:
            return None, ""


def _cursor_blob_id(value: object) -> bytes | str:
    """A blob id as the reader compares them: by its bytes when it is hex, whatever its case."""
    try:
        return bytes.fromhex(str(value))
    except ValueError:
        return str(value)


def _cursor_store_records(path: Path) -> Iterator[dict[str, Any] | None]:
    """The rows of a Cursor `store.db` that carry a shape, as census records.

    The root metadata row, the root blob it names (protobuf; fields only) and
    every message blob (JSON). That is a superset of what a reader of the
    current conversation opens: messages of abandoned branches stay in the
    store and are fingerprinted too. Other binary blobs are superseded roots
    and tree nodes; they are not records, except one the root lists as a
    message: that is the older chunked format no reader decodes, and it is
    reported as unparseable.

    The store is opened, and the metadata and the root found, the way the
    server's reader does it (`_open_sqlite_readonly`, `_cursor_meta_json`,
    `_cursor_blob_id`), so a store that reader decodes is one the census
    reads. How the metadata was written is part of its shape
    (`encoding:hex`), because not every reader takes both forms.
    """
    try:
        connection = _open_sqlite_readonly(path)
    except sqlite3.Error:
        yield None
        return
    try:
        root_id: bytes | str | None = None
        for key, value in connection.execute(
            "SELECT key, value FROM meta ORDER BY key"
        ):
            decoded, encoding = _cursor_meta_json(value)
            if not isinstance(decoded, dict):
                yield None
                continue
            if str(key) == "0" and decoded.get("latestRootBlobId"):
                root_id = _cursor_blob_id(decoded["latestRootBlobId"])
            yield {
                **decoded,
                f"encoding:{encoding}": True,
                "_census_store": "meta",
                "_census_meta_key": str(key),
            }
        binary: set[bytes | str] = set()
        roleless: dict[bytes | str, dict[str, Any]] = {}
        listed: list[bytes] = []
        for blob_id, data in connection.execute("SELECT id, data FROM blobs"):
            raw = data if isinstance(data, bytes) else str(data).encode()
            try:
                message = json.loads(raw)
            except ValueError:
                message = None
            if isinstance(message, dict):
                if "role" in message:
                    yield {**message, "_census_store": "message"}
                else:
                    # JSON content the agent stored (a file it read, a tool's
                    # payload). The readers take messages from the root's
                    # list, so it is a record only if the root lists it.
                    roleless[_cursor_blob_id(blob_id)] = message
                continue
            binary.add(_cursor_blob_id(blob_id))
            if root_id is not None and _cursor_blob_id(blob_id) == root_id:
                if not raw:
                    yield {"_census_store": "root", "_census_fields": [], "_census_empty": True}
                    continue
                parsed = _protobuf_fields(raw)
                if parsed is None:
                    yield None
                else:
                    fields, listed = parsed
                    yield {"_census_store": "root", "_census_fields": fields}
        for message_id in listed:
            if message_id in binary:
                yield None
            elif message_id in roleless:
                yield {**roleless[message_id], "_census_store": "message"}
    except sqlite3.Error:
        yield None
    finally:
        connection.close()


def _iter_records(path: Path, provider: str) -> Iterator[dict[str, Any] | None]:
    if provider == "cursor" and path.suffix == ".db":
        yield from _cursor_store_records(path)
        return

    if provider == "opencode" and path.suffix == ".db":
        try:
            connection = _open_sqlite_readonly(path)
            try:
                rows = connection.execute(
                    "SELECT m.data, p.data FROM part p JOIN message m ON m.id = p.message_id ORDER BY p.time_created, p.id"
                )
                for message_raw, part_raw in rows:
                    try:
                        message = json.loads(message_raw)
                        part = json.loads(part_raw)
                    except (TypeError, ValueError):
                        yield None
                        continue
                    if isinstance(message, dict) and isinstance(part, dict):
                        yield {"message": message, "part": part}
            finally:
                connection.close()
        except sqlite3.Error:
            yield None
        return

    if path.suffix == ".json" and provider == "antigravity":
        try:
            value = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            yield None
            return
        values = (
            value
            if isinstance(value, list)
            else (value.get("messages") if isinstance(value, dict) else None)
        )
        if isinstance(values, list):
            for item in values:
                if isinstance(item, dict):
                    item = dict(item)
                    item["_census_legacy_document"] = True
                    yield item
            return
        if isinstance(value, dict):
            yield value
        return

    try:
        with path.open("rb") as handle:
            for raw in handle:
                raw = raw.strip()
                if not raw:
                    continue
                try:
                    entry = json.loads(raw)
                except ValueError:
                    yield None
                    continue
                yield entry if isinstance(entry, dict) else None
    except OSError:
        yield None


def cli_versions(observed: dict[str, dict[str, Any]]) -> list[str]:
    """Every CLI version the lines a census read state, oldest first."""
    versions = {
        version
        for record in observed.values()
        for version in record.get("versions") or []
    }
    return sorted(versions, key=_version_key)


def census(files: list[Path], provider: str) -> dict[str, dict[str, Any]]:
    shaper = SHAPERS[provider]
    shapes: dict[str, dict[str, Any]] = defaultdict(
        lambda: {
            "count": 0,
            "files": set(),
            "versions": set(),
            "entrypoints": set(),
            "key_counts": defaultdict(int),
        }
    )
    for path in files:
        version = None
        entrypoint = None
        try:
            for entry in _iter_records(path, provider):
                if entry is None:
                    record = shapes["<unparseable>"]
                    record["count"] += 1
                    record["files"].add(str(path))
                    continue
                shape, keys, seen_version, seen_entrypoint = shaper(entry)
                version = seen_version or version
                entrypoint = seen_entrypoint or entrypoint
                record = shapes[shape]
                record["count"] += 1
                record["files"].add(str(path))
                if version:
                    record["versions"].add(version)
                if entrypoint:
                    record["entrypoints"].add(entrypoint)
                # Once per line: a key two blocks of one message both carry
                # must not hide a line that lacks it.
                for key in dict.fromkeys(keys):
                    record["key_counts"][key] += 1
        except OSError:
            continue
    out: dict[str, dict[str, Any]] = {}
    for shape, record in sorted(shapes.items()):
        versions = sorted(record["versions"], key=_version_key)
        out[shape] = {
            "count": record["count"],
            "files": len(record["files"]),
            "first_seen_version": versions[0] if versions else None,
            "last_seen_version": versions[-1] if versions else None,
            "versions": versions,
            "entrypoints": sorted(record["entrypoints"]),
            # Every key the shape carried on any line, and on how many lines:
            # the identity a renamed or dropped field shows up in.
            "keys": sorted(record["key_counts"]),
            "key_counts": dict(sorted(record["key_counts"].items())),
        }
    return out


def catalog_path(provider: str) -> Path:
    return CATALOG_DIR / f"{provider}.json"


def load_catalog(provider: str) -> dict[str, Any]:
    path = catalog_path(provider)
    if not path.exists():
        return {"provider": provider, "shapes": {}}
    return json.loads(path.read_text(encoding="utf-8"))


def _catalog_indent(path: Path) -> int:
    """The indent the committed catalog already uses, so a seed rewrites only the rows it changes."""
    try:
        second = path.read_text(encoding="utf-8").split("\n", 2)[1]
    except (OSError, IndexError):
        return 1
    return (len(second) - len(second.lstrip(" "))) or 1


def save_catalog(provider: str, catalog: dict[str, Any]) -> None:
    catalog["shapes"] = dict(sorted(catalog["shapes"].items()))
    path = catalog_path(provider)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(catalog, indent=_catalog_indent(path), sort_keys=False) + "\n", encoding="utf-8"
    )


def _family_parts(
    catalog: dict[str, Any], shape: str
) -> tuple[dict[str, Any], list[dict[str, Any]]] | None:
    """(the family that holds a shape, the family and each name entry the shape uses), or None."""
    segments = shape.split("/")
    for family in catalog.get("families") or []:
        pattern = family.get("segments") or []
        if len(pattern) != len(segments):
            continue
        parts: list[dict[str, Any]] = [family]
        for allowed, segment in zip(pattern, segments):
            if isinstance(allowed, str):
                if allowed != segment:
                    break
                continue
            names = segment.split("+")
            if not all(name in allowed for name in names):
                break
            parts.extend(allowed[name] for name in names)
        else:
            return family, parts
    return None


def _family_row(catalog: dict[str, Any], shape: str) -> dict[str, Any] | None:
    """The row a family gives a shape, or None when no family holds it.

    `baseline` is False when one of the names the shape uses has no recorded
    keys: `keys` is then only what the others are known to carry, and not
    something to compare the shape's keys against.
    """
    match = _family_parts(catalog, shape)
    if match is None:
        return None
    parts = match[1]
    classifications = dict.fromkeys(
        str(part["classification"])
        for part in parts
        if str(part.get("classification") or "").strip()
    )
    return {
        "classification": " + ".join(classifications),
        "keys": sorted({key for part in parts for key in part.get("keys") or []}),
        "baseline": all(part.get("keys") is not None for part in parts),
        "required_keys": sorted(
            {key for part in parts for key in part.get("required_keys") or []}
        ),
    }


def catalog_row(catalog: dict[str, Any], shape: str) -> dict[str, Any] | None:
    """What the catalog says of a shape: its own row, its family's, or both merged.

    A shape's own row keeps its classification and evidence; the keys and
    required keys its family knows are added to it, so a key the parser's arm
    is known to carry is not new on one combination of blocks. `keys` is None
    when nothing has recorded what the shape carries.
    """
    own = (catalog.get("shapes") or {}).get(shape)
    family = _family_row(catalog, shape)
    if family is None:
        return own
    if own is None:
        return {
            "classification": family["classification"],
            "keys": family["keys"] if family["baseline"] else None,
            "required_keys": family["required_keys"],
        }
    merged = dict(own)
    if own.get("keys") is not None:
        merged["keys"] = sorted(set(own["keys"]) | set(family["keys"]))
    else:
        merged["keys"] = family["keys"] if family["baseline"] else None
    merged["required_keys"] = sorted(
        set(own.get("required_keys") or []) | set(family["required_keys"])
    )
    return merged


def classified(catalog: dict[str, Any], shape: str) -> bool:
    row = catalog_row(catalog, shape)
    classification = str((row or {}).get("classification") or "").strip()
    return bool(classification) and classification != "unclassified"


def unclassified(
    catalog: dict[str, Any], observed: dict[str, dict[str, Any]]
) -> list[str]:
    return sorted(shape for shape in observed if not classified(catalog, shape))


def line_shape(provider: str, raw: bytes) -> tuple[str, str | None]:
    """(shape, CLI version) of one raw transcript line, as the Runtime Host names it."""
    try:
        entry = json.loads(raw)
    except ValueError:
        entry = None
    if not isinstance(entry, dict):
        return "<unparseable>", None
    shape, _keys, version, _entrypoint = SHAPERS[provider](entry)
    return shape, version


def shape_vectors() -> str:
    """`schemas/transcript-shape-vectors.json`: the shortest fixture line of each
    (provider, shape), with the shape, version and verdict this file gives it."""
    rows: dict[tuple[str, str], dict[str, Any]] = {}
    for provider, sources in VECTOR_FIXTURES.items():
        catalog = load_catalog(provider)
        for path in iter_files([str(REPO_ROOT / source) for source in sources], provider):
            for raw in path.read_bytes().splitlines():
                if not raw.strip():
                    continue
                shape, version = line_shape(provider, raw)
                line = raw.decode("utf-8")
                key = (provider, shape)
                if key in rows and len(rows[key]["line"]) <= len(line):
                    continue
                rows[key] = {
                    "provider": provider,
                    "shape": shape,
                    "version": version,
                    "classified": classified(catalog, shape),
                    "line": line,
                }
    document = {
        "about": "Written by `scripts/qa/transcript_census.py vectors --write` from the transcript fixtures it lists; "
        "runtime-host/crates/longhouse-runtime/src/shape_canary.rs must give every line the same shape, version and verdict.",
        "rows": [rows[key] for key in sorted(rows)],
    }
    return json.dumps(document, indent=1, ensure_ascii=False) + "\n"


def vectors(write: bool) -> int:
    expected = shape_vectors()
    if write:
        VECTORS_PATH.write_text(expected, encoding="utf-8")
        print(f"wrote {VECTORS_PATH.relative_to(REPO_ROOT)}")
        return 0
    current = VECTORS_PATH.read_text(encoding="utf-8") if VECTORS_PATH.exists() else ""
    if current != expected:
        print(
            f"{VECTORS_PATH.relative_to(REPO_ROOT)} is stale: run `python3 scripts/qa/transcript_census.py vectors --write`, "
            "then make the Runtime Host's shape canary pass `cargo test -p longhouse-runtime --bin longhouse-server shape_canary` in runtime-host/.",
            file=sys.stderr,
        )
        return 1
    print(f"{VECTORS_PATH.relative_to(REPO_ROOT)}: up to date")
    return 0


def drift(
    catalog: dict[str, Any], observed: dict[str, dict[str, Any]]
) -> dict[str, dict[str, Any]]:
    """Catalogued shapes observed without a key the parser requires.

    A signal's parser reads specific keys (`durationMs`, `info.last_token_usage.total_tokens`).
    A provider that renames or drops one keeps the discriminator, so only the
    key set can say the fact will silently stop. Reported per shape with how
    many of its lines lacked each key.
    """
    found: dict[str, dict[str, Any]] = {}
    for shape, record in observed.items():
        row = catalog_row(catalog, shape)
        if row is None:
            continue
        required = [
            key for key in (row.get("required_keys") or []) if isinstance(key, str)
        ]
        if not required:
            continue
        key_counts = record.get("key_counts") or {}
        missing = {
            key: record["count"] - int(key_counts.get(key, 0))
            for key in required
            if int(key_counts.get(key, 0)) < record["count"]
        }
        if missing:
            found[shape] = {"missing": missing, "lines": record["count"]}
    return found


def widened(
    catalog: dict[str, Any], observed: dict[str, dict[str, Any]]
) -> dict[str, list[str]]:
    """Catalogued shapes carrying keys the catalog has never recorded: something new to classify.

    A shape whose keys were never recorded (a row or a family name written
    from the parser's arm, before any transcript carried it) has no baseline,
    so nothing on it is new until `seed` records what it carries.
    """
    found: dict[str, list[str]] = {}
    for shape, record in observed.items():
        row = catalog_row(catalog, shape)
        if row is None or row.get("keys") is None:
            continue
        new_keys = sorted(set(record.get("keys") or []) - set(row["keys"]))
        if new_keys:
            found[shape] = new_keys
    return found


def seed(
    catalog: dict[str, Any], observed: dict[str, dict[str, Any]]
) -> tuple[int, int]:
    """Append unseen shapes; widen key sets and version ranges. Never delete.

    An unseen shape is `unclassified` unless a family already classifies it;
    then its row records only that it was seen, and with which keys.

    A key new to a family's shape is added to the family's own `keys` as well
    as the shape's row: the family states the line's keys once, so every
    combination of blocks knows it (a seed cannot tell a line key from a block
    key). A shape whose family has no baseline yet widens only its own row.
    """
    rows = catalog.setdefault("shapes", {})
    added = widened_rows = 0
    for shape, record in observed.items():
        match = _family_parts(catalog, shape)
        family_row = _family_row(catalog, shape)
        if match is not None and family_row is not None and family_row["baseline"]:
            new_keys = set(record.get("keys") or []) - set(family_row["keys"])
            if new_keys:
                family = match[0]
                family["keys"] = sorted(set(family.get("keys") or []) | new_keys)
        row = rows.get(shape)
        if row is None:
            family = _family_row(catalog, shape)
            rows[shape] = {
                "classification": (family or {}).get("classification")
                or "unclassified",
                "first_seen_version": record["first_seen_version"],
                "last_seen_version": record["last_seen_version"],
                "entrypoints": record["entrypoints"],
                "keys": record["keys"],
            }
            added += 1
            continue
        changed = False
        for bound, pick in (("first_seen_version", min), ("last_seen_version", max)):
            seen = record.get(bound)
            if seen and (
                not row.get(bound)
                or pick(row[bound], seen, key=_version_key) != row[bound]
            ):
                row[bound] = seen
                changed = True
        merged = sorted(set(row.get("entrypoints") or []) | set(record["entrypoints"]))
        if merged != (row.get("entrypoints") or []):
            row["entrypoints"] = merged
            changed = True
        merged_keys = sorted(set(row.get("keys") or []) | set(record.get("keys") or []))
        if merged_keys != (row.get("keys") or []):
            row["keys"] = merged_keys
            changed = True
        widened_rows += int(changed)
    return added, widened_rows


def accept(provider: str, files: list[Path]) -> int:
    """Record what `check --accept-new-keys` wrote: widen key sets and version ranges, as `seed` does."""

    catalog = load_catalog(provider)
    records: dict[str, dict[str, Any]] = {}
    for path in files:
        data = json.loads(path.read_text())
        if data.get("provider") != provider:
            print(f"{path}: written for {data.get('provider')!r}, not {provider!r}", file=sys.stderr)
            return 2
        records.update(data.get("shapes") or {})
    refused = unclassified(catalog, records)
    if refused:
        print(f"{provider}: refusing unclassified shape(s): {', '.join(refused)}", file=sys.stderr)
        return 1
    added, widened_rows = seed(catalog, records)
    save_catalog(provider, catalog)
    print(f"{provider}: accepted {len(records)} shape(s): {added} rows added, {widened_rows} rows widened")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("command", choices=("census", "check", "seed", "accept", "vectors"))
    parser.add_argument("--provider", choices=SUPPORTED_PROVIDERS)
    parser.add_argument("paths", nargs="*")
    parser.add_argument(
        "--json", action="store_true", help="census: emit JSON instead of a table"
    )
    parser.add_argument(
        "--write", action="store_true", help="vectors: rewrite the file instead of checking it"
    )
    parser.add_argument(
        "--accept-new-keys",
        type=Path,
        metavar="FILE",
        help="check: write shapes that only gained keys to FILE instead of failing on them",
    )
    # Intermixed: `paths` may be empty (for `vectors`), and a plain parse would
    # then end it before the options that precede the paths.
    args = parser.parse_intermixed_args(argv)

    if args.command == "vectors":
        return vectors(args.write)
    if args.provider is None or not args.paths:
        parser.error(f"{args.command} needs --provider and at least one PATH")
    if args.command == "accept":
        return accept(args.provider, [Path(path) for path in args.paths])

    files = iter_files(args.paths, args.provider)
    if not files:
        print("no transcript files found", file=sys.stderr)
        return 2
    observed = census(files, args.provider)

    if args.command == "census":
        if args.json:
            print(
                json.dumps(
                    {
                        "provider": args.provider,
                        "files": len(files),
                        "shapes": observed,
                    },
                    indent=1,
                )
            )
        else:
            print(f"{args.provider}: {len(files)} files, {len(observed)} shapes")
            for shape, record in sorted(
                observed.items(), key=lambda item: -item[1]["count"]
            ):
                print(
                    f"{record['count']:>8} {record['files']:>5} {record['first_seen_version'] or '-':<9} {record['last_seen_version'] or '-':<9} {','.join(record['entrypoints']) or '-':<14} {shape}"
                )
        return 0

    catalog = load_catalog(args.provider)
    if args.command == "seed":
        added, widened_rows = seed(catalog, observed)
        save_catalog(args.provider, catalog)
        print(
            f"{args.provider}: {added} shapes added, {widened_rows} rows widened, {len(catalog['shapes'])} total"
        )
        return 0

    missing = unclassified(catalog, observed)
    drifted = drift(catalog, observed)
    new_keys = widened(catalog, observed)
    if versions := cli_versions(observed):
        print(f"{args.provider}: written by CLI version(s) {', '.join(versions)}")
    if missing:
        print(
            f"{args.provider}: {len(missing)} unclassified shape(s) in {len(files)} file(s):"
        )
        for shape in missing:
            record = observed[shape]
            print(
                f"  {shape}  count={record['count']} versions={record['first_seen_version']}..{record['last_seen_version']} keys={','.join(record['keys'][:12])}"
            )
    if drifted:
        print(
            f"{args.provider}: {len(drifted)} shape(s) missing a key the parser requires:"
        )
        for shape, report in drifted.items():
            gaps = ", ".join(
                f"{key} absent in {count} of {report['lines']} lines"
                for key, count in report["missing"].items()
            )
            print(f"  {shape}  {gaps}")
    accepting = args.accept_new_keys is not None
    if accepting:
        # Only classified shapes: an unclassified one is already a failure above.
        accepted = {shape: observed[shape] for shape in new_keys if shape not in missing}
        args.accept_new_keys.write_text(
            json.dumps({"provider": args.provider, "shapes": accepted}, indent=1) + "\n"
        )
    if new_keys:
        verdict = f"accepted, recorded in {args.accept_new_keys}" if accepting else "seed to accept"
        print(
            f"{args.provider}: {len(new_keys)} shape(s) carry keys the catalog has never seen ({verdict}):"
        )
        for shape, keys in new_keys.items():
            print(f"  {shape}  +{','.join(keys)}")
    if missing or drifted or (new_keys and not accepting):
        return 1
    if new_keys:
        print(
            f"{args.provider}: {len(observed)} shapes, all classified, every required key present"
        )
        return 0
    print(
        f"{args.provider}: {len(observed)} shapes, all classified, every required key present, no new keys"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
