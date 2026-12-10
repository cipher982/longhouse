"""The ``compaction`` object a compaction row serves.

The engine writes ``item.compaction`` on every compaction record (spec:
control-plane/docs/specs/context-compaction.md): the provider's own key for
the compaction, which part of it the record is (marker, summary, or the whole
thing), and the numbers the provider wrote, with any number computed from
several fields named in ``derived``. This module serves that object as is.
Clients fold the rows that share a key (a marker's ``covers`` lists the other
keys its summary may carry) and draw the result; they never pair or parse.

Rows rendered before the engine wrote ``item.compaction`` (engine parser
revisions before v9, on sessions no host can rebuild from raw) are read here
once, from the ``context.compaction`` fact at their position and the label the
old engine wrote. ``assign_legacy_keys`` gives such a summary its marker's key
when it directly follows the marker. This legacy path is the only place that
reads a label or text length; it goes away when no old render remains.
"""

from __future__ import annotations

import re
from collections.abc import Mapping
from collections.abc import Sequence
from typing import Any

from zerg.storage_v2.render_objects import COMPACTION_COUNTS

# The labels engines before v9 wrote on a marker, with their `[key=value]` numbers.
_LEGACY_LABEL = re.compile(
    r"^(?P<label>conversation compacted|context compacted|context microcompacted|microcompacted[^\[\n]*?)\s*(?:\[(?P<hints>[^\]\n]*)\])?$",
    re.IGNORECASE,
)
_LEGACY_HINTS = {"pre_tokens": "pre_tokens", "tokens_saved": "tokens_saved", "tokensSaved": "tokens_saved", "duration_ms": "duration_ms"}
# Providers whose pre-v9 `context.compaction` fact held the summarising call's
# tokens rather than the context before and after.
_LEGACY_SUMMARY_CALL_FACTS = frozenset({"antigravity", "opencode"})
# Old renders classified Claude's one-line session title (`type: summary`) as a
# compaction; a Claude summary the agent resumed from is longer or spans lines.
_LEGACY_SUMMARY_MIN_CHARS = 200


def _counts(source: Mapping[str, Any]) -> dict[str, int]:
    return {field: source[field] for field in COMPACTION_COUNTS if type(source.get(field)) is int and source[field] >= 0}


def _legacy(event: Mapping[str, Any], event_id: str, fact: Mapping[str, Any] | None, provider: str) -> dict[str, Any] | None:
    """A pre-v9 compaction row, from its fact and the label the old engine wrote."""

    text = str(event.get("content_text") or "").strip()
    match = _LEGACY_LABEL.match(text)
    served: dict[str, Any] = {"key": f"legacy:{event_id}", "kind": "full", "derived": [], "legacy": True}
    if match:
        served["part"] = "marker"
        if "micro" in match.group("label").lower():
            served["kind"] = "micro"
        for pair in (match.group("hints") or "").split():
            name, _, value = pair.partition("=")
            if name == "trigger" and value:
                served["trigger"] = value.lower()
            elif name in _LEGACY_HINTS and value.isdigit():
                served[_LEGACY_HINTS[name]] = int(value)
    elif text and (provider != "claude" or "\n" in text or len(text) >= _LEGACY_SUMMARY_MIN_CHARS):
        served["part"] = "whole"
        served["summary"] = "text"
    elif fact is not None or provider != "claude":
        served["part"] = "marker"
    else:
        return None
    if fact is not None:
        served.update(_counts(fact))
        if provider in _LEGACY_SUMMARY_CALL_FACTS:
            # Those engines stored the summarising call's tokens: what it read
            # (input plus cached) as pre_tokens, what it wrote as post_tokens.
            if "post_tokens" in served:
                served["summary_tokens"] = served.pop("post_tokens")
            if "pre_tokens" in served:
                served["derived"] = ["pre_tokens"]
        trigger = fact.get("trigger")
        if isinstance(trigger, str) and trigger.strip():
            served["trigger"] = trigger.strip().lower()
        if fact.get("boundary_kind") == "microcompact":
            served["kind"] = "micro"
    return served


def served_compaction(event: Mapping[str, Any], event_id: str, fact: object, provider: str = "") -> dict[str, Any] | None:
    """The compaction a stored row records, or None when it records none."""

    item = event.get("item")
    native = item.get("compaction") if isinstance(item, Mapping) else None
    if isinstance(native, Mapping):
        served: dict[str, Any] = {
            "key": str(native["key"]),
            "part": native["part"],
            "kind": native.get("kind", "full"),
            "derived": list(native.get("derived") or []),
            **_counts(native),
        }
        for field in ("trigger", "summary"):
            if isinstance(native.get(field), str):
                served[field] = native[field]
        if native.get("covers"):
            served["covers"] = list(native["covers"])
        return served
    if event.get("interaction_kind") == "compaction_boundary":
        return _legacy(event, event_id, fact if isinstance(fact, Mapping) else None, provider)
    return None


def assign_legacy_keys(events: Sequence[Mapping[str, Any]]) -> None:
    """Give an old-render summary its marker's key when it directly follows it.

    Old renders carry no provider key, so a marker and the summary row the
    provider wrote right after it (Claude) are joined by adjacency, the rule
    those renders were always drawn with.
    """

    previous: dict[str, Any] | None = None
    for event in events:
        compaction = event.get("compaction")
        if not isinstance(compaction, dict):
            # Provider context nobody sees does not separate the two.
            if event.get("interaction_kind") != "provider_system":
                previous = None
            continue
        if (
            compaction.get("legacy")
            and compaction.get("part") == "whole"
            and previous is not None
            and previous.get("legacy")
            and previous.get("part") == "marker"
            and previous.get("kind") == "full"
        ):
            compaction["key"] = previous["key"]
            compaction["part"] = "summary"
        previous = compaction
