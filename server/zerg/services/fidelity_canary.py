"""Live fidelity canary for served workspace and subagent projections.

Runs stateless, zero-I/O structural invariants on served session projections so
representation regressions on real user traffic (raw XML entities, denominator
drift, active/recent delegation overlap, pending-agent mismatch, missing child
titles) surface immediately on ``GET /api/agents/ingest-health`` beside
``shape_canary``.

Only anomaly codes, provider names, counts, and timestamps are stored. No user
text or session content is ever retained. The table is bounded in memory and
clears on process restart.
"""

from __future__ import annotations

import logging
import re
import threading
from collections.abc import Mapping
from collections.abc import Sequence
from datetime import UTC
from datetime import datetime
from typing import Any

logger = logging.getLogger(__name__)

RAW_XML_ENTITY_RE = re.compile(r"&(?:amp|lt|gt|quot|apos|#\d+|#x[0-9a-fA-F]+);")
LEGACY_DELEGATION_NOUN_RE = re.compile(r"\b(?:subagents?|shells?)\b", re.IGNORECASE)

MAX_ANOMALIES = 200
MAX_KIND_CHARS = 80


class FidelityCanary:
    """Bounded per-(provider, kind) counter of served fidelity anomalies."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._rows: dict[tuple[str, str], dict[str, Any]] = {}
        self.overflowed = 0
        self.observed = 0

    def record(self, provider: str, kind: str, *, count: int = 1) -> None:
        if count <= 0:
            return
        prov = (provider or "unknown").strip().lower() or "unknown"
        anomaly = (kind or "unknown").strip()[:MAX_KIND_CHARS] or "unknown"
        now = datetime.now(UTC)
        with self._lock:
            key = (prov, anomaly)
            row = self._rows.get(key)
            if row is None:
                if len(self._rows) >= MAX_ANOMALIES:
                    self.overflowed += count
                    return
                row = self._rows[key] = {"count": 0, "first_seen_at": now}
            row["count"] += count
            row["last_seen_at"] = now

    def observe_workspace(self, workspace: Mapping[str, Any] | None) -> list[str]:
        """Inspect one served workspace envelope and record any structural anomalies."""
        if not isinstance(workspace, Mapping):
            return []
        with self._lock:
            self.observed += 1
        try:
            detected = detect_workspace_anomalies(workspace)
        except Exception:  # noqa: BLE001 - canary must never fail a workspace read
            logger.debug("fidelity canary workspace check failed", exc_info=True)
            return []
        if not detected:
            return []
        session = workspace.get("session") if isinstance(workspace.get("session"), Mapping) else {}
        provider = str(session.get("provider") or "unknown")
        for kind in detected:
            self.record(provider, kind)
        return detected

    def observe_subagents(self, provider: str, subagents: Sequence[Mapping[str, Any]] | None) -> list[str]:
        """Inspect one served subagent list and record any structural anomalies."""
        if not subagents:
            return []
        with self._lock:
            self.observed += 1
        detected: list[str] = []
        try:
            for child in subagents:
                if not isinstance(child, Mapping):
                    continue
                desc = str(child.get("description") or "").strip()
                title = str(child.get("title") or "").strip()
                if desc and not title:
                    detected.append("subagent_missing_provider_title")
        except Exception:  # noqa: BLE001 - canary must never fail a subagents read
            logger.debug("fidelity canary subagents check failed", exc_info=True)
            return []
        for kind in detected:
            self.record(provider, kind)
        return detected

    def snapshot(self) -> list[dict[str, Any]]:
        with self._lock:
            return [{"provider": provider, "kind": kind, **row} for (provider, kind), row in sorted(self._rows.items())]

    def stats(self) -> dict[str, int]:
        with self._lock:
            return {"observed": self.observed, "overflowed": self.overflowed}

    def reset(self) -> None:
        with self._lock:
            self._rows.clear()
            self.overflowed = 0
            self.observed = 0


def detect_workspace_anomalies(workspace: Mapping[str, Any]) -> list[str]:
    """Pure detector returning zero or more anomaly codes for a workspace envelope."""
    found: list[str] = []
    session = workspace.get("session") if isinstance(workspace.get("session"), Mapping) else {}
    state = session.get("session_state") if isinstance(session.get("session_state"), Mapping) else {}
    delegation = state.get("delegation") if isinstance(state.get("delegation"), Mapping) else {}
    projection = workspace.get("projection") if isinstance(workspace.get("projection"), Mapping) else {}
    items = projection.get("items") if isinstance(projection.get("items"), list) else []

    raw_xml_seen = False
    tail_pending_agents: int | None = None
    for row in items:
        if not isinstance(row, Mapping):
            continue
        ev = row.get("event") if isinstance(row.get("event"), Mapping) else {}
        tn = ev.get("task_notification") if isinstance(ev.get("task_notification"), Mapping) else None
        if not raw_xml_seen and tn is not None:
            for field_name in ("summary", "stream_label"):
                val = tn.get(field_name)
                if isinstance(val, str) and (RAW_XML_ENTITY_RE.search(val) or "<task-notification>" in val):
                    raw_xml_seen = True
                    break
        if not raw_xml_seen and ev.get("interaction_kind") == "provider_notification":
            text = ev.get("content_text")
            if isinstance(text, str) and (RAW_XML_ENTITY_RE.search(text) or "<task-notification>" in text):
                raw_xml_seen = True
        turn_end = ev.get("turn_end") if isinstance(ev.get("turn_end"), Mapping) else None
        if turn_end is not None and isinstance(turn_end.get("pending_background_agents"), int):
            tail_pending_agents = int(turn_end["pending_background_agents"])
    if raw_xml_seen:
        found.append("raw_xml_entity_in_notice")

    active_items = delegation.get("items") if isinstance(delegation.get("items"), list) else []
    recent_items = delegation.get("recent_items") if isinstance(delegation.get("recent_items"), list) else []
    active_ids = {str(it.get("id")) for it in active_items if isinstance(it, Mapping) and it.get("id")}
    recent_ids = {str(it.get("id")) for it in recent_items if isinstance(it, Mapping) and it.get("id")}
    if active_ids & recent_ids:
        found.append("delegation_active_recent_overlap")

    non_internal = sum(1 for it in active_items if isinstance(it, Mapping) and not it.get("internal"))
    if isinstance(delegation.get("items"), list) and delegation.get("count") != non_internal:
        found.append("delegation_count_mismatch")

    runtime_display = session.get("runtime_display") if isinstance(session.get("runtime_display"), Mapping) else {}
    lifecycle = str(runtime_display.get("lifecycle") or "")
    if (
        tail_pending_agents is not None
        and tail_pending_agents > 0
        and lifecycle == "open"
        and delegation.get("count") == 0
        and delegation.get("state") == "none"
    ):
        found.append("pending_agents_without_delegation")

    presentation = state.get("presentation") if isinstance(state.get("presentation"), Mapping) else {}
    primary = presentation.get("primary") if isinstance(presentation.get("primary"), Mapping) else {}
    primary_label = primary.get("label")
    if isinstance(primary_label, str) and LEGACY_DELEGATION_NOUN_RE.search(primary_label):
        found.append("legacy_delegation_noun")

    usage = session.get("usage_latest") if isinstance(session.get("usage_latest"), Mapping) else None
    if usage is not None:
        cw = usage.get("context_window")
        ct = usage.get("context_tokens")
        cap = usage.get("compaction_threshold")
        pct = usage.get("used_percent")
        if (
            isinstance(cw, int)
            and cw > 0
            and isinstance(ct, int)
            and ct > 0
            and isinstance(cap, int)
            and cap != cw
            and isinstance(pct, (int, float))
        ):
            expected_pct = round((ct / cw) * 100.0, 1)
            if abs(float(pct) - expected_pct) > 0.15:
                found.append("usage_percent_denominator_drift")

    return found


canary = FidelityCanary()
