"""The words for background work, shared by every label that counts it.

The session label ("Waiting on 2 commands"), the background line and a turn
end's "2 commands kept running" count the same kinds with the same nouns.
"""

from __future__ import annotations

from collections.abc import Mapping

DELEGATION_NOUNS: dict[str, str] = {
    "subagent": "agent",
    "agent": "agent",
    "shell": "command",
    "workflow": "workflow",
    "teammate": "teammate",
    "monitor": "monitor",
    "mcp_task": "MCP task",
    "cloud_session": "cloud session",
    "timer": "timer",
}

DELEGATION_KIND_ORDER = ("subagent", "shell", "monitor", "workflow", "teammate", "cloud_session", "mcp_task", "timer", "other")


def counted_kinds(kinds: Mapping[str, int]) -> list[str]:
    """Each kind as a counted noun, in a fixed order: ["1 agent", "2 commands"]."""
    parts = []
    for kind in DELEGATION_KIND_ORDER:
        if kind == "subagent":
            count = kinds.get("subagent", 0) + kinds.get("agent", 0)
        elif kind == "other":
            count = sum(amount for name, amount in kinds.items() if name not in DELEGATION_NOUNS)
        else:
            count = kinds.get(kind, 0)
        if count:
            noun = DELEGATION_NOUNS.get(kind, "task")
            parts.append(f"{count} {noun}{'' if count == 1 else 's'}")
    return parts
