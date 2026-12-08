"""Parser for Claude Code native JSONL session format.

Claude Code stores sessions at ~/.claude/projects/{encoded_cwd}/{sessionId}.jsonl

Each line is a JSON object with a "type" field:
- "user": User message
- "assistant": Assistant message (may contain text and/or tool_use)
- "summary": Session summary (compaction metadata)
- "file-history-snapshot": File tracking snapshot
- "system" (subtype compact_boundary/microcompact_boundary): compaction boundary markers
- "progress": High-volume hook/tool progress updates (kept in source archive; skipped as events)

This parser extracts user/assistant/tool events plus compaction-adjacent system
events and converts them to a normalized format for the agents schema.
"""

from __future__ import annotations

import json
import logging
import uuid
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timezone
from pathlib import Path
from typing import Iterator

from zerg.provider_contract.provider_interaction_semantics import claude_provider_system_record
from zerg.provider_contract.provider_interaction_semantics import claude_task_notification_display

try:
    import orjson as _json_mod

    def _loads(s: str | bytes) -> dict:
        return _json_mod.loads(s)

    _JSONDecodeError: type[Exception] = _json_mod.JSONDecodeError

except ImportError:
    import json as _json_mod_std

    def _loads(s: str | bytes) -> dict:  # type: ignore[misc]
        return _json_mod_std.loads(s)

    _JSONDecodeError = _json_mod_std.JSONDecodeError  # type: ignore[assignment]

logger = logging.getLogger(__name__)
_EMPTY_TOOL_RESULT_PLACEHOLDER = "[empty tool result]"


@dataclass
class ParsedEvent:
    """A normalized event extracted from Claude Code JSONL."""

    uuid: str
    session_id: str
    timestamp: datetime
    role: str  # 'user' | 'assistant' | 'tool' | 'system'
    content_text: str | None = None
    tool_name: str | None = None
    tool_input_json: object | None = None
    tool_output_text: str | None = None
    tool_call_id: str | None = None  # cross-provider call/result linkage ID
    source_offset: int = 0  # byte offset in file
    raw_type: str = ""  # original type (user, assistant, summary, etc.)
    raw_line: str = ""  # original JSONL line for lossless archiving

    def to_event_ingest(self, source_path: str) -> dict:
        """Convert to EventIngest format for the API."""
        return {
            "role": self.role,
            "content_text": self.content_text,
            "tool_name": self.tool_name,
            "tool_input_json": self.tool_input_json,
            "tool_output_text": self.tool_output_text,
            "tool_call_id": self.tool_call_id,
            "timestamp": self.timestamp.isoformat(),
            "source_path": source_path,
            "source_offset": self.source_offset,
            "raw_json": self.raw_line if self.raw_line else None,
        }


@dataclass
class ParsedSession:
    """Metadata extracted from a Claude Code session file."""

    session_id: str
    cwd: str | None = None
    git_branch: str | None = None
    project: str | None = None
    started_at: datetime | None = None
    ended_at: datetime | None = None
    version: str | None = None  # Claude Code version
    events: list[ParsedEvent] = field(default_factory=list)


def _parse_timestamp(ts: str | None) -> datetime | None:
    """Parse ISO timestamp string to datetime."""
    if not ts or not isinstance(ts, str):
        return None
    try:
        # Handle both with and without timezone
        if ts.endswith("Z"):
            ts = ts[:-1] + "+00:00"
        return datetime.fromisoformat(ts)
    except (ValueError, TypeError):
        return None


def _find_git_dir(cwd: Path) -> Path | None:
    current = cwd
    while True:
        candidate = current / ".git"
        if candidate.exists():
            return candidate
        parent = current.parent
        if parent == current:
            return None
        current = parent


def _derive_project_from_cwd(cwd: str | None) -> str | None:
    cwd = (cwd or "").strip()
    if not cwd:
        return None

    cwd_path = Path(cwd)
    git_dir = _find_git_dir(cwd_path)
    if git_dir is not None:
        git_root = git_dir.parent
        return git_root.name or None

    label = cwd_path.name.strip()
    if label == "workspace":
        return None
    return label or None


def _extract_user_content(message: dict) -> str | None:
    """Extract text content from a user message."""
    content = message.get("content", "")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        # Concatenate text parts
        parts = []
        for item in content:
            if isinstance(item, dict):
                if item.get("type") == "text":
                    parts.append(item.get("text", ""))
                elif item.get("type") == "tool_result":
                    # Tool result in user message (response to assistant tool call)
                    result = item.get("content", "")
                    if isinstance(result, str):
                        parts.append(result)
            elif isinstance(item, str):
                parts.append(item)
        return "\n".join(parts) if parts else None
    return None


def _extract_assistant_events(
    obj: dict,
    session_id: str,
    offset: int,
    raw_line: str = "",
) -> Iterator[ParsedEvent]:
    """Extract events from an assistant message.

    Assistant messages can contain:
    - text: Regular response text
    - tool_use: Tool calls (need to be paired with results from user messages)
    - thinking: Internal reasoning (skip for now)
    """
    message = obj.get("message", {})
    content = message.get("content", [])
    timestamp = _parse_timestamp(obj.get("timestamp"))
    msg_uuid = obj.get("uuid", str(uuid.uuid4()))

    if not timestamp:
        timestamp = datetime.now(timezone.utc)

    if not isinstance(content, list):
        return

    first = True
    for idx, item in enumerate(content):
        if not isinstance(item, dict):
            continue

        item_type = item.get("type")

        if item_type == "text":
            text = item.get("text", "")
            if text.strip():
                yield ParsedEvent(
                    uuid=f"{msg_uuid}-text-{idx}",
                    session_id=session_id,
                    timestamp=timestamp,
                    role="assistant",
                    content_text=text,
                    source_offset=offset,
                    raw_type="assistant",
                    raw_line=raw_line if first else "",
                )
                first = False

        elif item_type == "tool_use":
            tool_name = item.get("name", "")
            tool_input = item.get("input", {})
            tool_id = item.get("id", "")

            yield ParsedEvent(
                uuid=f"{msg_uuid}-tool-{tool_id or idx}",
                session_id=session_id,
                timestamp=timestamp,
                role="assistant",
                tool_name=tool_name,
                tool_input_json=tool_input,
                tool_call_id=tool_id or None,
                source_offset=offset,
                raw_type="assistant",
                raw_line=raw_line if first else "",
            )
            first = False


def _extract_tool_results(
    obj: dict,
    session_id: str,
    offset: int,
    raw_line: str = "",
) -> Iterator[ParsedEvent]:
    """Extract tool results from user messages (responses to tool_use).

    When Claude calls a tool, the result comes back in a user message
    with content containing tool_result items.
    """
    message = obj.get("message", {})
    content = message.get("content", [])
    timestamp = _parse_timestamp(obj.get("timestamp"))
    msg_uuid = obj.get("uuid", str(uuid.uuid4()))

    if not timestamp:
        timestamp = datetime.now(timezone.utc)

    if not isinstance(content, list):
        return

    first = True
    for idx, item in enumerate(content):
        if not isinstance(item, dict):
            continue

        if item.get("type") == "tool_result":
            tool_use_id = item.get("tool_use_id", "")
            result_content = item.get("content", "")
            is_error = item.get("is_error", False)

            # Content can be string or list
            if isinstance(result_content, list):
                parts = []
                image_count = 0
                tool_refs: list[str] = []
                part_types: list[str] = []
                for part in result_content:
                    if isinstance(part, dict) and part.get("type") == "text":
                        parts.append(part.get("text", ""))
                        continue
                    if isinstance(part, dict):
                        part_type = str(part.get("type") or "object")
                        if part_type == "image":
                            image_count += 1
                        elif part_type == "tool_reference":
                            tool_name = part.get("tool_name")
                            if isinstance(tool_name, str) and tool_name:
                                tool_refs.append(tool_name)
                        if part_type not in part_types:
                            part_types.append(part_type)
                    elif isinstance(part, str):
                        parts.append(part)
                result_text = "\n".join(parts) or None
                if not result_text:
                    if image_count > 0:
                        result_text = "[image result]" if image_count == 1 else f"[{image_count} image results]"
                    elif tool_refs:
                        preview = ", ".join(tool_refs[:3])
                        suffix = f", +{len(tool_refs) - 3} more" if len(tool_refs) > 3 else ""
                        result_text = f"[tool references: {preview}{suffix}]"
                    elif part_types:
                        result_text = f"[non-text tool result: {', '.join(part_types)}]"
                    else:
                        result_text = None
            else:
                if isinstance(result_content, str):
                    result_text = result_content or None
                elif result_content is None:
                    result_text = None
                else:
                    result_text = json.dumps(result_content, separators=(",", ":"), ensure_ascii=False)

            # Emit placeholder for empty-content error results so call stays paired
            if not result_text and is_error:
                result_text = "[tool error]"
            elif not result_text:
                result_text = _EMPTY_TOOL_RESULT_PLACEHOLDER

            if result_text:
                yield ParsedEvent(
                    uuid=f"{msg_uuid}-result-{tool_use_id or idx}",
                    session_id=session_id,
                    timestamp=timestamp,
                    role="tool",
                    tool_output_text=result_text,
                    tool_call_id=tool_use_id or None,
                    source_offset=offset,
                    raw_type="tool_result",
                    raw_line=raw_line if first else "",
                )
                first = False


def parse_tool_result_events_from_raw_line(raw_line: str, *, session_id: str, offset: int) -> list[ParsedEvent]:
    """Parse only role=tool result events from one archived Claude JSONL line."""
    try:
        obj = _loads(raw_line)
    except _JSONDecodeError:
        return []
    if not isinstance(obj, dict) or obj.get("type") != "user":
        return []
    return list(_extract_tool_results(obj, session_id=session_id, offset=offset, raw_line=raw_line))


def _compact_metadata_hint(metadata: object) -> str | None:
    """Build a compact metadata hint string from compactMetadata payload."""
    if not isinstance(metadata, dict):
        return None

    parts: list[str] = []
    trigger = metadata.get("trigger")
    if isinstance(trigger, str) and trigger.strip():
        parts.append(f"trigger={trigger}")

    pre_tokens = metadata.get("preTokens")
    if isinstance(pre_tokens, int):
        parts.append(f"pre_tokens={pre_tokens}")

    tokens_saved = metadata.get("tokensSaved")
    if type(tokens_saved) is int:
        parts.append(f"tokens_saved={tokens_saved}")

    return " ".join(parts) if parts else None


def _extract_compaction_metadata_event(
    obj: dict,
    session_id: str,
    offset: int,
    raw_line: str = "",
) -> ParsedEvent | None:
    """Extract compaction-adjacent metadata as role=system events."""
    event_type = obj.get("type", "")
    timestamp = _parse_timestamp(obj.get("timestamp"))
    raw_type = event_type
    content: str | None = None

    if event_type == "summary":
        summary = obj.get("summary")
        if isinstance(summary, str) and summary.strip():
            content = summary
        else:
            content = "Conversation compacted"
    elif event_type == "file-history-snapshot":
        snapshot = obj.get("snapshot")
        snapshot_ts = None
        if isinstance(snapshot, dict):
            snapshot_ts = _parse_timestamp(snapshot.get("timestamp"))
        if not timestamp:
            timestamp = snapshot_ts
        content = "File history snapshot"
        if snapshot_ts is not None:
            content = f"{content} ({snapshot_ts.isoformat()})"
    elif event_type == "system":
        subtype = obj.get("subtype")
        if subtype not in ("compact_boundary", "microcompact_boundary"):
            return None
        raw_type = str(subtype)
        raw_content = obj.get("content")
        if isinstance(raw_content, str) and raw_content.strip():
            content = raw_content
        elif subtype == "microcompact_boundary":
            content = "Context microcompacted"
        else:
            content = "Conversation compacted"

        metadata_key = "microcompactMetadata" if subtype == "microcompact_boundary" else "compactMetadata"
        hint = _compact_metadata_hint(obj.get(metadata_key))
        if hint:
            content = f"{content} [{hint}]"
    else:
        return None

    if not timestamp:
        timestamp = datetime.now(timezone.utc)

    return ParsedEvent(
        uuid=str(obj.get("uuid") or f"meta-{raw_type}-{offset}"),
        session_id=session_id,
        timestamp=timestamp,
        role="system",
        content_text=content,
        source_offset=offset,
        raw_type=raw_type,
        raw_line=raw_line,
    )


# The Machine Agent's stand-in for a source record over the host's per-record
# limit (engine raw_records::SKIPPED_RECORD_TYPE). Same uuid and text as the
# engine's parser, so both render one notice.
SKIPPED_RECORD_TYPE = "longhouse_skipped_record"


def _skipped_record_event(obj: dict, *, session_id: str, offset: int, raw_line: str, timestamp: datetime | None) -> ParsedEvent:
    skipped_bytes = obj.get("skipped_bytes")
    size = f" ({skipped_bytes / (1024 * 1024):.1f} MiB)" if type(skipped_bytes) is int and skipped_bytes >= 0 else ""
    return ParsedEvent(
        uuid=str(uuid.uuid5(uuid.NAMESPACE_URL, f"longhouse:skipped-record:{session_id}:{offset}")),
        session_id=session_id,
        timestamp=timestamp or datetime.now(timezone.utc),
        role="system",
        content_text=f"A transcript record too large to sync{size} was skipped. The rest of this session synced normally.",
        source_offset=offset,
        raw_type=SKIPPED_RECORD_TYPE,
        raw_line=raw_line,
    )


def parse_session_file(path: Path, offset: int = 0) -> Iterator[ParsedEvent]:
    """Parse Claude Code JSONL file starting from byte offset.

    Args:
        path: Path to the session JSONL file
        offset: Byte offset to start reading from (for incremental sync)

    Yields:
        ParsedEvent objects for each meaningful event in the file

    The session_id is extracted from the filename (UUID.jsonl).
    """
    session_id = path.stem  # filename without .jsonl
    carried_ts: datetime | None = None

    try:
        with open(path, "rb") as f:
            f.seek(offset)

            while True:
                line_offset = f.tell()
                line = f.readline()

                if not line:
                    break

                line_text = line.decode("utf-8", errors="replace").strip()
                if not line_text:
                    continue

                try:
                    obj = _loads(line_text)
                except _JSONDecodeError as e:
                    logger.warning(f"Failed to parse JSON at offset {line_offset}: {e}")
                    continue

                event_type = obj.get("type", "")
                carried_ts = _parse_timestamp(obj.get("timestamp")) or carried_ts

                if event_type == SKIPPED_RECORD_TYPE:
                    yield _skipped_record_event(obj, session_id=session_id, offset=line_offset, raw_line=line_text, timestamp=carried_ts)
                    continue

                metadata_event = _extract_compaction_metadata_event(obj, session_id, line_offset, raw_line=line_text)
                if metadata_event is not None:
                    yield metadata_event
                    continue

                # Progress events are high-volume hook/tool noise (hundreds per session).
                # Intentionally dropped as parsed events — source archive keeps the bytes.
                if event_type == "progress":
                    continue

                if event_type == "user":
                    message = obj.get("message", {})
                    content = message.get("content", [])

                    notification_text = claude_task_notification_display(obj)
                    if notification_text is not None:
                        timestamp = _parse_timestamp(obj.get("timestamp")) or datetime.now(timezone.utc)
                        yield ParsedEvent(
                            uuid=obj.get("uuid", str(uuid.uuid4())),
                            session_id=session_id,
                            timestamp=timestamp,
                            role="system",
                            content_text=notification_text,
                            source_offset=line_offset,
                            raw_type="claude_task_notification",
                            raw_line=line_text,
                        )
                        continue

                    if claude_provider_system_record(obj):
                        text = _extract_user_content(message)
                        if text and text.strip():
                            timestamp = _parse_timestamp(obj.get("timestamp")) or datetime.now(timezone.utc)
                            raw_type = "claude_compact_summary" if obj.get("isCompactSummary") is True else "claude_meta"
                            yield ParsedEvent(
                                uuid=obj.get("uuid", str(uuid.uuid4())),
                                session_id=session_id,
                                timestamp=timestamp,
                                role="system",
                                content_text=text,
                                source_offset=line_offset,
                                raw_type=raw_type,
                                raw_line=line_text,
                            )
                        continue

                    has_tool_result = False
                    if isinstance(content, list):
                        for item in content:
                            if isinstance(item, dict) and item.get("type") == "tool_result":
                                has_tool_result = True
                                break

                    if has_tool_result:
                        yield from _extract_tool_results(obj, session_id, line_offset, raw_line=line_text)
                    else:
                        text = _extract_user_content(message)
                        if text and text.strip():
                            timestamp = _parse_timestamp(obj.get("timestamp"))
                            if not timestamp:
                                timestamp = datetime.now(timezone.utc)

                            yield ParsedEvent(
                                uuid=obj.get("uuid", str(uuid.uuid4())),
                                session_id=session_id,
                                timestamp=timestamp,
                                role="user",
                                content_text=text,
                                source_offset=line_offset,
                                raw_type="user",
                                raw_line=line_text,
                            )

                elif event_type == "assistant":
                    yield from _extract_assistant_events(obj, session_id, line_offset, raw_line=line_text)

    except Exception as e:
        logger.exception(f"Error parsing session file {path}: {e}")


def parse_session_file_with_offset(path: Path, offset: int = 0) -> tuple[list[ParsedEvent], int]:
    """Parse session file and return events with last good byte offset.

    Returns:
        Tuple of (events, last_good_offset) where last_good_offset is the byte
        position after the last successfully parsed line.  A half-written line
        at EOF is excluded.
    """
    events, last_good_offset, _ = _parse_with_offset_tracking(path, offset)
    return events, last_good_offset


def parse_session_file_full(path: Path, offset: int = 0) -> tuple[list[ParsedEvent], int, ParsedSession]:
    """Parse session file, returning events + metadata in a single pass.

    Eliminates the redundant file re-read that extract_session_metadata()
    would perform. Use this instead of calling parse_session_file_with_offset()
    followed by extract_session_metadata().

    Returns:
        Tuple of (events, last_good_offset, metadata)
    """
    events, last_good_offset, meta = _parse_with_offset_tracking(path, offset, collect_metadata=True)
    # meta is always set when collect_metadata=True
    assert meta is not None
    return events, last_good_offset, meta


def _parse_with_offset_tracking(
    path: Path, offset: int = 0, *, collect_metadata: bool = False
) -> tuple[list[ParsedEvent], int, ParsedSession | None]:
    """Parse session file tracking the last good byte offset.

    When collect_metadata=True, extracts session metadata (cwd, branch,
    timestamps) during the same parse pass — eliminating the redundant
    file re-read that extract_session_metadata() would perform.
    """
    session_id = path.stem
    last_good_offset = offset
    events: list[ParsedEvent] = []
    carried_ts: datetime | None = None

    # Metadata collection (only when requested)
    meta: ParsedSession | None = None
    if collect_metadata:
        meta = ParsedSession(session_id=session_id)
        _min_ts: datetime | None = None
        _max_ts: datetime | None = None

    try:
        with open(path, "rb") as f:
            f.seek(offset)

            while True:
                line_offset = f.tell()
                line = f.readline()

                if not line:
                    break

                after_line = f.tell()

                line_text = line.decode("utf-8", errors="replace").strip()
                if not line_text:
                    last_good_offset = after_line
                    continue

                try:
                    obj = _loads(line_text)
                except _JSONDecodeError as e:
                    logger.warning(f"Failed to parse JSON at offset {line_offset}: {e}")
                    continue

                last_good_offset = after_line

                # Collect metadata from every parsed line (cheap field lookups)
                if meta is not None:
                    if "cwd" in obj and not meta.cwd:
                        meta.cwd = obj["cwd"]
                    if "gitBranch" in obj and not meta.git_branch:
                        meta.git_branch = obj["gitBranch"]
                    if "version" in obj and not meta.version:
                        meta.version = obj["version"]
                    ts = _parse_timestamp(obj.get("timestamp"))
                    if ts:
                        if _min_ts is None or ts < _min_ts:
                            _min_ts = ts
                        if _max_ts is None or ts > _max_ts:
                            _max_ts = ts

                event_type = obj.get("type", "")
                carried_ts = _parse_timestamp(obj.get("timestamp")) or carried_ts

                if event_type == SKIPPED_RECORD_TYPE:
                    events.append(
                        _skipped_record_event(obj, session_id=session_id, offset=line_offset, raw_line=line_text, timestamp=carried_ts)
                    )
                    continue

                metadata_event = _extract_compaction_metadata_event(obj, session_id, line_offset, raw_line=line_text)
                if metadata_event is not None:
                    events.append(metadata_event)
                    continue

                # Progress events are high-volume hook/tool noise (hundreds per session).
                # Intentionally dropped as parsed events — source archive keeps the bytes.
                if event_type == "progress":
                    continue

                if event_type == "user":
                    message = obj.get("message", {})
                    content = message.get("content", [])

                    notification_text = claude_task_notification_display(obj)
                    if notification_text is not None:
                        timestamp = _parse_timestamp(obj.get("timestamp")) or datetime.now(timezone.utc)
                        events.append(
                            ParsedEvent(
                                uuid=obj.get("uuid", str(uuid.uuid4())),
                                session_id=session_id,
                                timestamp=timestamp,
                                role="system",
                                content_text=notification_text,
                                source_offset=line_offset,
                                raw_type="claude_task_notification",
                                raw_line=line_text,
                            )
                        )
                        continue

                    if claude_provider_system_record(obj):
                        text = _extract_user_content(message)
                        if text and text.strip():
                            timestamp = _parse_timestamp(obj.get("timestamp")) or datetime.now(timezone.utc)
                            raw_type = "claude_compact_summary" if obj.get("isCompactSummary") is True else "claude_meta"
                            events.append(
                                ParsedEvent(
                                    uuid=obj.get("uuid", str(uuid.uuid4())),
                                    session_id=session_id,
                                    timestamp=timestamp,
                                    role="system",
                                    content_text=text,
                                    source_offset=line_offset,
                                    raw_type=raw_type,
                                    raw_line=line_text,
                                )
                            )
                        continue

                    has_tool_result = False
                    if isinstance(content, list):
                        for item in content:
                            if isinstance(item, dict) and item.get("type") == "tool_result":
                                has_tool_result = True
                                break

                    if has_tool_result:
                        events.extend(_extract_tool_results(obj, session_id, line_offset, raw_line=line_text))
                    else:
                        text = _extract_user_content(message)
                        if text and text.strip():
                            timestamp = _parse_timestamp(obj.get("timestamp"))
                            if not timestamp:
                                timestamp = datetime.now(timezone.utc)

                            events.append(
                                ParsedEvent(
                                    uuid=obj.get("uuid", str(uuid.uuid4())),
                                    session_id=session_id,
                                    timestamp=timestamp,
                                    role="user",
                                    content_text=text,
                                    source_offset=line_offset,
                                    raw_type="user",
                                    raw_line=line_text,
                                )
                            )

                elif event_type == "assistant":
                    events.extend(_extract_assistant_events(obj, session_id, line_offset, raw_line=line_text))

    except Exception as e:
        logger.exception(f"Error parsing session file {path}: {e}")

    # Finalize metadata
    if meta is not None:
        meta.project = _derive_project_from_cwd(meta.cwd)
        meta.started_at = _min_ts
        meta.ended_at = _max_ts

    return events, last_good_offset, meta


def extract_session_metadata(path: Path) -> ParsedSession:
    """Extract session metadata from a Claude Code JSONL file.

    Reads the file to extract:
    - session_id (from filename)
    - cwd (from first user/assistant message)
    - git_branch
    - project (derived from cwd)
    - started_at (earliest timestamp)
    - ended_at (latest timestamp)
    """
    session_id = path.stem
    result = ParsedSession(session_id=session_id)

    timestamps: list[datetime] = []

    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue

                try:
                    obj = _loads(line)
                except _JSONDecodeError:
                    continue

                # Extract metadata from any message type that has it
                if "cwd" in obj and not result.cwd:
                    result.cwd = obj["cwd"]

                if "gitBranch" in obj and not result.git_branch:
                    result.git_branch = obj["gitBranch"]

                if "version" in obj and not result.version:
                    result.version = obj["version"]

                # Collect timestamps
                ts = _parse_timestamp(obj.get("timestamp"))
                if ts:
                    timestamps.append(ts)

        # Derive project from cwd
        result.project = _derive_project_from_cwd(result.cwd)

        # Set time bounds
        if timestamps:
            result.started_at = min(timestamps)
            result.ended_at = max(timestamps)

    except Exception as e:
        logger.warning(f"Error extracting metadata from {path}: {e}")

    return result
