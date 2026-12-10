"""Every provider's compaction becomes one served row with structured facts.

Spec: control-plane/docs/specs/context-compaction.md.
"""

from __future__ import annotations

from uuid import uuid4

import pytest

from zerg.provider_contract.provider_interaction_semantics import INTERACTION_COMPACTION_BOUNDARY
from zerg.provider_contract.provider_interaction_semantics import INTERACTION_PROVIDER_SYSTEM
from zerg.provider_contract.provider_interaction_semantics import classify_provider_interaction
from zerg.provider_contract.provider_interaction_semantics import semantic_event_included
from zerg.services.storage_v2_workspace import _event_projection
from zerg.services.storage_v2_workspace import served_compaction

RESUME = "# Resuming from a compaction\n\nYou are continuing work on the task described above."


@pytest.mark.parametrize(
    ("provider", "role", "raw"),
    [
        # The summary Antigravity resumes from; before this it was a hidden system row.
        ("antigravity", "system", {"source": "SYSTEM", "type": "CHECKPOINT", "status": "DONE", "content": RESUME}),
        # Claude's summary row follows its compact_boundary; older renders stored it as role user.
        (
            "claude",
            "user",
            {"type": "user", "isCompactSummary": True, "isMeta": True, "message": {"content": "This session is being continued"}},
        ),
        ("claude", "system", {"type": "user", "isCompactSummary": True, "message": {"content": "This session is being continued"}}),
        ("pi", "system", {"type": "message", "message": {"role": "compactionSummary", "summary": "Earlier work"}}),
    ],
    ids=["antigravity-checkpoint", "claude-summary-user", "claude-summary-system", "pi-summary-message"],
)
def test_compaction_summaries_classify_as_compaction_rows(provider, role, raw):
    classified = classify_provider_interaction(provider, role=role, content_text="summary", raw_json=raw)
    assert classified["interaction_kind"] == INTERACTION_COMPACTION_BOUNDARY
    assert classified["title_eligible"] is False
    assert classified["starts_turn"] is False
    assert classified["counts_as_user_message"] is False
    assert not semantic_event_included(
        provider, role=role, content_text="summary", raw_json=raw, interaction_kind=INTERACTION_COMPACTION_BOUNDARY
    )


def test_other_antigravity_system_rows_stay_provider_system():
    raw = {"source": "SYSTEM", "type": "SYSTEM_MESSAGE", "content": "Reminder: work efficiently."}
    assert classify_provider_interaction("antigravity", role="system", content_text="x", raw_json=raw)["interaction_kind"] == (
        INTERACTION_PROVIDER_SYSTEM
    )


def test_a_user_row_named_checkpoint_is_not_a_compaction():
    raw = {"source": "USER_EXPLICIT", "type": "USER_INPUT", "content": "CHECKPOINT"}
    assert classify_provider_interaction("antigravity", role="user", content_text="x", raw_json=raw)["interaction_kind"] != (
        INTERACTION_COMPACTION_BOUNDARY
    )


def test_served_compaction_keeps_reported_counts_only():
    assert served_compaction(None) is None
    assert served_compaction({"trigger": "Auto", "pre_tokens": 167_000, "post_tokens": 9_000, "duration_ms": 41_000}) == {
        "trigger": "auto",
        "pre_tokens": 167_000,
        "post_tokens": 9_000,
        "duration_ms": 41_000,
        "micro": False,
    }
    assert served_compaction({"boundary_kind": "microcompact", "tokens_saved": 12_000, "pre_tokens": "x"}) == {
        "tokens_saved": 12_000,
        "micro": True,
    }


def _project(interaction_kind, facts):
    event = {
        "event_id": "e1",
        "cursor": "c1",
        "role": "system",
        "timestamp": "2026-12-10T16:19:52Z",
        "content_text": RESUME,
        "interaction_kind": interaction_kind,
        "raw_locator": {"source_position": 7, "event_subordinal": 0},
    }
    return _event_projection(
        event,
        session_id=uuid4(),
        closed=False,
        provider="antigravity",
        completed_tool_call_ids=set(),
        cursor_run_ended=False,
        facts_by_pos={7: facts},
    )["event"]


def test_compaction_row_serves_the_fact_at_its_position():
    served = _project(INTERACTION_COMPACTION_BOUNDARY, {"context.compaction": {"pre_tokens": 516_045, "post_tokens": 6_243}})
    assert served["compaction"] == {"pre_tokens": 516_045, "post_tokens": 6_243, "micro": False}
    assert served["content_text"] == RESUME


def test_other_rows_never_carry_compaction():
    served = _project("provider_system", {"context.compaction": {"pre_tokens": 1}})
    assert served["compaction"] is None
