"""One fake for the session search: both lanes and the catalog hydration.

`install_session_search` replaces the three boundaries `search_sessions` crosses
(`_lexical_recall_matches`, `_semantic_recall_matches`, `read_live_catalog_sessions`)
so route and service tests share one stand-in instead of each rebuilding it.
"""

from __future__ import annotations

from datetime import datetime
from datetime import timezone
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

from zerg.routers import agents_search
from zerg.services.session_views import RecallMatch
from zerg.services.session_views import SessionResponse


def make_match(session_id: Any, *, score: float = 1.0, evidence: str | None = None, role: str | None = None, event_id=None) -> RecallMatch:
    return RecallMatch(
        session_id=str(session_id), chunk_index=0, score=score, evidence=evidence, matched_role=role, match_event_id=event_id
    )


def make_session(session_id: Any, **overrides) -> SessionResponse:
    values: dict[str, Any] = {
        "id": str(session_id),
        "user_hidden_from_timeline": False,
        "environment": "development",
        "user_messages": 1,
        "device_id": None,
        "timeline_anchor_at": datetime.now(timezone.utc),
        "origin_label": "cube",
        "match_snippet": None,
        "match_score": None,
    }
    values.update(overrides)
    return SessionResponse.model_construct(**values)


def install_session_search(monkeypatch, *, lexical=(), dense=(), sessions=None) -> SimpleNamespace:
    """Patch both lanes and the catalog. A lane given an Exception raises it.

    `sessions` maps id -> SessionResponse (or None for "catalog cannot project
    it"); ids not listed get a plain visible session. Returns the recorded
    calls: `lexical`/`dense` kwargs, and `batches` (requested ids per catalog read).
    """

    calls = SimpleNamespace(lexical=[], dense=[], batches=[], owners=[])

    def lane(name, outcome):
        async def run(**kwargs):
            getattr(calls, name).append(kwargs)
            if isinstance(outcome, BaseException):
                raise outcome
            matches = [match.model_copy() for match in outcome]
            if len({match.score for match in matches}) <= 1:
                # Equal default scores would let score-ordering reshuffle the
                # list by id; give the order the test wrote down its own scores.
                for position, match in enumerate(matches):
                    match.score = float(len(matches) - position)
            return matches

        return run

    def read_sessions(requested, *, owner_id):
        calls.batches.append([str(item) for item in requested])
        calls.owners.append(owner_id)
        known = sessions or {}
        return [(known[str(item)] if str(item) in known else make_session(item), None, "9") for item in requested]

    monkeypatch.setattr(agents_search, "_lexical_recall_matches", lane("lexical", lexical))
    monkeypatch.setattr(agents_search, "_semantic_recall_matches", lane("dense", dense))
    monkeypatch.setattr(agents_search, "read_live_catalog_sessions", read_sessions)
    return calls


async def run_search(**overrides) -> agents_search.SessionSearchPage:
    values: dict[str, Any] = {
        "owner_id": 7,
        "query": "needle",
        "project": None,
        "provider": None,
        "environment": None,
        "days_back": 14,
        "include_test": False,
        "include_automation": False,
        "hide_autonomous": True,
        "limit": 10,
        "timeout_seconds": 5.0,
    }
    values.update(overrides)
    return await agents_search.search_sessions(**values)


def new_ids(count: int) -> list[str]:
    return [str(uuid4()) for _ in range(count)]
