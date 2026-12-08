"""Live fidelity canary for served workspace projections.

Runs stateless, zero-I/O structural invariants on served session projections so
representation regressions on real user traffic surface on
``GET /api/agents/ingest-health`` beside ``shape_canary`` without false alarms:

- ``unparsed_task_notification_markup``: unparsed ``<task-notification>`` tags or
  escaped shell-operator XML leaks (``&amp;&amp;``, ``&quot;...&quot;``) in
  top-level or multi-entry ``task_notification`` notices.
- ``pending_agents_without_delegation``: open session whose canonical tail
  ``pending_background_agent_count > 0`` while served delegation is ``none``/0.
- ``delegation_active_recent_overlap``: same delegation ID present in both
  active ``items`` and retired ``recent_items``.
- ``legacy_delegation_noun``: delegated-work presentation label using legacy
  ``subagent``/``shell`` wording instead of unified ``agent``/``command``/``monitor``.

Only anomaly codes, provider names, counts, and timestamps are stored. No user
text or session content is ever retained. The table is bounded in memory and
clears on process restart.
"""

from __future__ import annotations

import logging
import re
import threading
from collections.abc import Mapping
from datetime import UTC
from datetime import datetime
from typing import Any

logger = logging.getLogger(__name__)

# Flag unparsed Claude task-notification XML markup or escaped shell-operator
# sequences without false-firing on legitimately decoded single `&amp;` text.
UNPARSED_TASK_MARKUP_RE = re.compile(r"</?task-(?:notification|id|status|summary|result|usage)>|&amp;&amp;|&quot;[^&]*&quot;")
LEGACY_DELEGATION_NOUN_RE = re.compile(r"\b(?:subagents?|shells?)\b", re.IGNORECASE)

MAX_ANOMALIES = 200
MAX_KIND_CHARS = 80
MAX_SEEN_SESSION_KEYS = 2048


class FidelityCanary:
    """Bounded per-(provider, kind) counter of served fidelity anomalies."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._rows: dict[tuple[str, str], dict[str, Any]] = {}
        self._seen_session_anomalies: dict[tuple[str, str, str], None] = {}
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
        session_id = str(session.get("id") or "").strip()
        for kind in detected:
            if session_id:
                dedupe_key = (session_id, provider.strip().lower() or "unknown", kind)
                with self._lock:
                    if dedupe_key in self._seen_session_anomalies:
                        continue
                    if len(self._seen_session_anomalies) >= MAX_SEEN_SESSION_KEYS:
                        oldest = next(iter(self._seen_session_anomalies))
                        del self._seen_session_anomalies[oldest]
                    self._seen_session_anomalies[dedupe_key] = None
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
            self._seen_session_anomalies.clear()
            self.overflowed = 0
            self.observed = 0


def _iter_task_notification_texts(tn: Mapping[str, Any]) -> list[str]:
    texts: list[str] = []
    for field_name in ("summary", "stream_label"):
        val = tn.get(field_name)
        if isinstance(val, str) and val:
            texts.append(val)
    entries = tn.get("entries")
    if isinstance(entries, list):
        for entry in entries:
            if not isinstance(entry, Mapping):
                continue
            for field_name in ("summary", "stream_label"):
                val = entry.get(field_name)
                if isinstance(val, str) and val:
                    texts.append(val)
    return texts


def detect_workspace_anomalies(workspace: Mapping[str, Any]) -> list[str]:
    """Pure detector returning zero or more anomaly codes for a workspace envelope."""
    found: list[str] = []
    session = workspace.get("session") if isinstance(workspace.get("session"), Mapping) else {}
    state = session.get("session_state") if isinstance(session.get("session_state"), Mapping) else {}
    delegation = state.get("delegation") if isinstance(state.get("delegation"), Mapping) else {}
    projection = workspace.get("projection") if isinstance(workspace.get("projection"), Mapping) else {}
    items = projection.get("items") if isinstance(projection.get("items"), list) else []

    unparsed_markup_seen = False
    for row in items:
        if not isinstance(row, Mapping):
            continue
        ev = row.get("event") if isinstance(row.get("event"), Mapping) else {}
        tn = ev.get("task_notification") if isinstance(ev.get("task_notification"), Mapping) else None
        if tn is not None:
            for val in _iter_task_notification_texts(tn):
                if UNPARSED_TASK_MARKUP_RE.search(val):
                    unparsed_markup_seen = True
                    break
        if not unparsed_markup_seen and ev.get("interaction_kind") == "provider_notification":
            text = ev.get("content_text")
            if isinstance(text, str) and UNPARSED_TASK_MARKUP_RE.search(text):
                unparsed_markup_seen = True
        if unparsed_markup_seen:
            break
    if unparsed_markup_seen:
        found.append("unparsed_task_notification_markup")

    active_items = delegation.get("items") if isinstance(delegation.get("items"), list) else []
    recent_items = delegation.get("recent_items") if isinstance(delegation.get("recent_items"), list) else []
    active_ids = {str(it.get("id")) for it in active_items if isinstance(it, Mapping) and it.get("id")}
    recent_ids = {str(it.get("id")) for it in recent_items if isinstance(it, Mapping) and it.get("id")}
    if active_ids & recent_ids:
        found.append("delegation_active_recent_overlap")

    runtime_display = session.get("runtime_display") if isinstance(session.get("runtime_display"), Mapping) else {}
    lifecycle = str(runtime_display.get("lifecycle") or "")
    pending_bg = session.get("pending_background_agent_count")
    if (
        type(pending_bg) is int
        and pending_bg > 0
        and lifecycle == "open"
        and delegation.get("count") == 0
        and delegation.get("state") == "none"
    ):
        found.append("pending_agents_without_delegation")

    # Scope legacy-noun checks strictly to delegation presentation keys so tool
    # execution labels (e.g. "Running a subagent" from config/tool-tiers.json)
    # and user-authored text never trigger false positives.
    presentation = state.get("presentation") if isinstance(state.get("presentation"), Mapping) else {}
    primary = presentation.get("primary") if isinstance(presentation.get("primary"), Mapping) else {}
    primary_key = str(primary.get("key") or "")
    primary_label = primary.get("label")
    if (
        (primary_key == "delegated_work" or primary_key.endswith("_with_background"))
        and isinstance(primary_label, str)
        and LEGACY_DELEGATION_NOUN_RE.search(primary_label)
    ):
        found.append("legacy_delegation_noun")

    # Claude runtime producers emit typed task kinds (subagent / shell / monitor /
    # teammate / workflow); seeing untyped `other` items on a live Claude delegation
    # means task_type normalization or cross-source enrichment regressed.
    provider = str(session.get("provider") or "").strip().lower()
    if (
        provider == "claude"
        and delegation.get("source") in {"claude_console", "claude_hook"}
        and delegation.get("state") == "pending"
        and any(isinstance(it, Mapping) and not it.get("internal") and it.get("kind") == "other" for it in active_items)
    ):
        found.append("delegation_untyped_console_items")

    return found


canary = FidelityCanary()
