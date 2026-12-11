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
from zerg.services.compaction_view import assign_legacy_keys
from zerg.services.compaction_view import served_compaction
from zerg.services.storage_v2_workspace import _event_projection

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


def test_an_antigravity_checkpoint_that_did_not_finish_is_not_a_compaction():
    """The engine gives only a DONE checkpoint compaction facts; the row the
    server classifies must agree, or the reader serves a compaction from the
    legacy path. Every checkpoint on david010 (533, both machines, 2026-12-11)
    is DONE; nothing else has been seen to say what another status means."""
    raw = {"source": "SYSTEM", "type": "CHECKPOINT", "status": "RUNNING", "content": RESUME}
    assert classify_provider_interaction("antigravity", role="system", content_text="x", raw_json=raw)["interaction_kind"] != (
        INTERACTION_COMPACTION_BOUNDARY
    )


def test_claude_session_title_is_not_a_compaction():
    raw = {"type": "summary", "summary": "Fix the login bug", "leafUuid": "u9"}
    assert classify_provider_interaction("claude", role="system", content_text="x", raw_json=raw)["interaction_kind"] != (
        INTERACTION_COMPACTION_BOUNDARY
    )


NATIVE = {
    "key": "m1",
    "part": "marker",
    "kind": "full",
    "trigger": "manual",
    "pre_tokens": 269_600,
    "post_tokens": 15_700,
    "duration_ms": 144_000,
    "covers": ["a1", "a2"],
}


def test_native_compaction_serves_the_engine_object():
    event = {
        "interaction_kind": "compaction_boundary",
        "content_text": "Conversation compacted",
        "item": {"kind": "compaction", "compaction": NATIVE},
    }
    served = served_compaction(event, "e1", {"pre_tokens": 1})
    assert served == {**NATIVE, "derived": []}


def test_derived_counts_stay_named():
    native = {
        "key": "c1",
        "part": "whole",
        "kind": "full",
        "pre_tokens": 516_045,
        "summary_tokens": 900,
        "summary": "text",
        "derived": ["pre_tokens"],
    }
    served = served_compaction({"item": {"kind": "compaction", "compaction": native}}, "e1", None)
    assert served["derived"] == ["pre_tokens"]
    assert served["summary"] == "text"


def test_legacy_marker_reads_label_and_fact():
    event = {"interaction_kind": "compaction_boundary", "content_text": "Conversation compacted [trigger=auto pre_tokens=167000]"}
    served = served_compaction(event, "e1", {"post_tokens": 9_000, "duration_ms": 41_000})
    assert served == {
        "key": "legacy:e1",
        "part": "marker",
        "kind": "full",
        "trigger": "auto",
        "pre_tokens": 167_000,
        "post_tokens": 9_000,
        "duration_ms": 41_000,
        "derived": [],
        "legacy": True,
    }
    micro = served_compaction(
        {"interaction_kind": "compaction_boundary", "content_text": "Context microcompacted"}, "e2", {"tokens_saved": 12_000}
    )
    assert micro["kind"] == "micro" and micro["tokens_saved"] == 12_000


def test_legacy_summary_joins_the_marker_it_follows():
    marker = {
        "compaction": served_compaction({"interaction_kind": "compaction_boundary", "content_text": "Conversation compacted"}, "m", None)
    }
    summary = {"compaction": served_compaction({"interaction_kind": "compaction_boundary", "content_text": RESUME}, "s", None)}
    lone = {"compaction": served_compaction({"interaction_kind": "compaction_boundary", "content_text": RESUME}, "t", None)}
    assign_legacy_keys([marker, summary, {"compaction": None}, lone])
    assert summary["compaction"]["key"] == marker["compaction"]["key"] == "legacy:m"
    assert summary["compaction"]["part"] == "summary"
    assert lone["compaction"]["key"] == "legacy:t" and lone["compaction"]["part"] == "whole"


def test_native_rows_never_join_by_adjacency():
    marker = {"compaction": {**NATIVE, "derived": []}}
    summary = {"compaction": served_compaction({"interaction_kind": "compaction_boundary", "content_text": RESUME}, "s", None)}
    assign_legacy_keys([marker, summary])
    assert summary["compaction"]["key"] == "legacy:s"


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
    assert served["compaction"] == {
        "key": "legacy:e1",
        "part": "whole",
        "kind": "full",
        "summary": "text",
        "pre_tokens": 516_045,
        "summary_tokens": 6_243,
        "derived": ["pre_tokens"],
        "legacy": True,
    }
    assert served["content_text"] == RESUME


def test_other_rows_never_carry_compaction():
    served = _project("provider_system", {"context.compaction": {"pre_tokens": 1}})
    assert served["compaction"] is None


def test_old_session_title_row_is_served_as_provider_context():
    event = {
        "event_id": "e1",
        "cursor": "c1",
        "role": "system",
        "timestamp": "2026-12-10T16:19:52Z",
        "content_text": "Fix the login bug",
        "interaction_kind": INTERACTION_COMPACTION_BOUNDARY,
        "raw_locator": {"source_position": 7, "event_subordinal": 0},
    }
    served = _event_projection(
        event, session_id=uuid4(), closed=False, provider="claude", completed_tool_call_ids=set(), cursor_run_ended=False, facts_by_pos={}
    )["event"]
    assert served["compaction"] is None
    assert served["interaction_kind"] == INTERACTION_PROVIDER_SYSTEM


def test_legacy_short_summary_from_other_providers_stays_a_summary():
    event = {"interaction_kind": "compaction_boundary", "content_text": "Earlier context"}
    served = served_compaction(event, "e1", {"pre_tokens": 1_200}, "pi")
    assert served["part"] == "whole" and served["summary"] == "text" and served["pre_tokens"] == 1_200
    # Only Claude's one-line session title is dropped.
    assert served_compaction(event, "e1", None, "claude") is None


def test_hidden_provider_context_does_not_split_a_legacy_pair():
    marker = {
        "compaction": served_compaction({"interaction_kind": "compaction_boundary", "content_text": "Conversation compacted"}, "m", None)
    }
    hidden = {"compaction": None, "interaction_kind": "provider_system"}
    summary = {"compaction": served_compaction({"interaction_kind": "compaction_boundary", "content_text": RESUME}, "s", None)}
    assign_legacy_keys([marker, hidden, summary])
    assert summary["compaction"]["key"] == "legacy:m"


def test_served_item_drops_the_raw_compaction():
    event = {
        "event_id": "e1",
        "cursor": "c1",
        "role": "system",
        "timestamp": "2026-12-10T16:19:52Z",
        "content_text": "Conversation compacted",
        "interaction_kind": INTERACTION_COMPACTION_BOUNDARY,
        "item": {"kind": "compaction", "compaction": NATIVE},
        "raw_locator": {"source_position": 7, "event_subordinal": 0},
    }
    served = _event_projection(
        event, session_id=uuid4(), closed=False, provider="claude", completed_tool_call_ids=set(), cursor_run_ended=False, facts_by_pos={}
    )["event"]
    assert served["item"] == {"kind": "compaction"}
    assert served["compaction"]["covers"] == ["a1", "a2"]


def test_stored_compaction_kind_ignores_claude_session_titles():
    from zerg.services.agents.compaction import classify_compaction_kind

    assert classify_compaction_kind('{"type":"summary","summary":"Fix the login bug","leafUuid":"u9"}') is None
    assert classify_compaction_kind('{"type":"system","subtype":"compact_boundary"}') == "compact_boundary"


def test_legacy_antigravity_fact_reads_as_the_summarising_call():
    event = {"interaction_kind": "compaction_boundary", "content_text": RESUME}
    served = served_compaction(event, "e1", {"pre_tokens": 514_760, "post_tokens": 6_010}, "antigravity")
    assert served["pre_tokens"] == 514_760
    assert served["summary_tokens"] == 6_010
    assert "post_tokens" not in served
    assert served["derived"] == ["pre_tokens"]
    # Claude's post_tokens is the context after.
    claude = served_compaction(
        {"interaction_kind": "compaction_boundary", "content_text": "Conversation compacted"}, "e2", {"post_tokens": 9_000}, "claude"
    )
    assert claude["post_tokens"] == 9_000
