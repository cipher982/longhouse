"""Tool results from one archived Claude Code JSONL line.

Transcripts are parsed by the engine (`engine/src/pipeline/parser.rs`), on the
Machine Agent and in the host's normalizer. This is only what the orphan
tool-result repair (`zerg.services.tool_result_repair`) needs: it rereads one
archived `user` line to recover a tool_result the served timeline lost.
"""

from __future__ import annotations

import json
import uuid
from dataclasses import dataclass
from datetime import datetime
from datetime import timezone
from typing import Iterator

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
