from __future__ import annotations

import asyncio
import json
import os
import signal
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID

import pytest

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from tests_lite._process_helpers import child_is_gone
from zerg.services.render_object_workers import RenderObjectWorkerError
from zerg.services.render_object_workers import RenderObjectWorkerPool
from zerg.services.storage_v2_semantics import StorageV2SemanticRecoveryError
from zerg.services.storage_v2_semantics import _repaired_interaction_kind
from zerg.services.storage_v2_semantics import _semantic_repair_replay_set
from zerg.services.storage_v2_semantics import enrich_render_interaction_kinds
from zerg.services.storage_v2_semantics import recover_render_interaction_kinds
from zerg.services.storage_v2_semantics import repair_storage_session_semantic_projection
from zerg.storage_v2.envelope_wire import parse_render_spec as _parse_render_spec
from zerg.storage_v2.raw_objects import RawObjectSpec
from zerg.storage_v2.raw_objects import RawRecord
from zerg.storage_v2.raw_objects import read_raw_object
from zerg.storage_v2.raw_objects import seal_raw_object
from zerg.storage_v2.render_objects import MAX_ORDER_TIME_US
from zerg.storage_v2.render_objects import MAX_RENDER_COMPRESSED_BYTES
from zerg.storage_v2.render_objects import MIN_ORDER_TIME_US
from zerg.storage_v2.render_objects import RenderObjectCorruptError
from zerg.storage_v2.render_objects import RenderObjectSpec
from zerg.storage_v2.render_objects import RenderObjectValidationError
from zerg.storage_v2.render_objects import RenderRecord
from zerg.storage_v2.render_objects import decode_render_object
from zerg.storage_v2.render_objects import encode_render_object
from zerg.storage_v2.render_objects import read_render_object
from zerg.storage_v2.render_objects import seal_render_object


def _spec() -> RenderObjectSpec:
    return RenderObjectSpec(
        session_id=UUID("018f0c3a-7b2d-7f10-8a11-123456789abc"),
        render_generation=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"),
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="codex",
        opaque_source_id="history.jsonl",
        source_epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
        source_envelope_id="a" * 64,
        records=(
            RenderRecord(
                event_id="user-1",
                order_time_us=1_700_000_000_000_000,
                source_position=0,
                event_subordinal=0,
                role="user",
                content_text="Build it",
            ),
            RenderRecord(
                event_id="tool-1",
                order_time_us=1_700_000_001_000_000,
                source_position=10,
                event_subordinal=0,
                role="assistant",
                tool_name="apply_patch",
                tool_input_json={"patch": "*** Begin Patch"},
                tool_call_id="call-1",
                raw_record_ordinal=1,
            ),
        ),
    )


def test_sparse_render_preserves_explicit_tool_values_and_reads_dense_history(tmp_path):
    base = _spec()
    tool = replace(base.records[1], tool_input_json={"missing": None, "flag": False, "n": 0}, tool_output_text="x" * 70000)
    spec = replace(base, records=(replace(base.records[0], content_text=""), tool))
    payload = json.loads(encode_render_object(spec))
    assert "tool_name" not in payload["records"][0]
    assert payload["records"][0]["content_text"] == ""
    assert payload["records"][1]["tool_input_json"] == tool.tool_input_json
    payload["records"][0]["tool_name"] = None
    assert decode_render_object(json.dumps(payload).encode()) == spec
    sealed = seal_render_object(tmp_path, spec)
    assert read_render_object(tmp_path, sealed.object_path, expected_object_hash=sealed.object_hash).spec == spec


def test_render_object_is_deterministic_verified_and_summarized(tmp_path):
    spec = _spec()
    sealed = seal_render_object(tmp_path, spec)
    replay = seal_render_object(tmp_path, spec)
    assert replay.object_hash == sealed.object_hash
    assert replay.reused is True
    assert sealed.event_count == 2
    assert sealed.user_messages == 1
    assert sealed.tool_calls == 1
    assert sealed.first_user_message_preview == "Build it"
    decoded = read_render_object(tmp_path, sealed.object_path, expected_object_hash=sealed.object_hash)
    assert decoded.spec == spec


def test_render_object_bounds_existing_corrupt_reads_before_allocation(tmp_path, monkeypatch):
    sealed = seal_render_object(tmp_path, _spec())
    path = tmp_path / sealed.object_path
    path.write_bytes(b"x" * (MAX_RENDER_COMPRESSED_BYTES + 1))
    monkeypatch.setattr(
        type(path),
        "read_bytes",
        lambda *_args, **_kwargs: pytest.fail("render object read must be bounded"),
    )

    with pytest.raises(RenderObjectCorruptError, match="exceeds 8 MiB|compressed hash mismatch"):
        read_render_object(tmp_path, sealed.object_path, expected_object_hash=sealed.object_hash)
    with pytest.raises(RenderObjectCorruptError, match="exceeds 8 MiB"):
        seal_render_object(tmp_path, _spec())


def test_render_summary_counts_only_committed_prose_and_preserves_partial_records(tmp_path):
    base = _spec()
    prose = tuple(
        RenderRecord(
            event_id=event_id,
            order_time_us=1_700_000_002_000_000 + index,
            source_position=20 + index,
            event_subordinal=0,
            role="assistant",
            content_text=event_id,
            branch_kind=branch_kind,
        )
        for index, (event_id, branch_kind) in enumerate(
            (("committed", "root"), ("private reasoning", "reasoning"), ("failed attempt", "abandoned"))
        )
    )
    spec = replace(base, provider="cursor", records=(*base.records, *prose))
    sealed = seal_render_object(tmp_path, spec)
    assert (sealed.event_count, sealed.user_messages, sealed.assistant_messages, sealed.tool_calls, sealed.abandoned_events) == (
        5,
        1,
        1,
        1,
        1,
    )
    decoded = read_render_object(tmp_path, sealed.object_path, expected_object_hash=sealed.object_hash)
    assert [(record.event_id, record.branch_kind) for record in decoded.spec.records[-3:]] == [
        ("committed", "root"),
        ("private reasoning", "reasoning"),
        ("failed attempt", "abandoned"),
    ]


def test_render_aggregate_keeps_claude_control_raw_but_excludes_it_from_semantics(tmp_path):
    spec = _spec()
    claude = replace(
        spec,
        provider="claude",
        records=(
            RenderRecord(
                event_id="command",
                order_time_us=1_700_000_000_000_000,
                source_position=0,
                event_subordinal=0,
                role="user",
                content_text="<command-name>/effort</command-name><command-args>high</command-args>",
                interaction_kind="local_control",
            ),
            RenderRecord(
                event_id="prompt",
                order_time_us=1_700_000_000_000_001,
                source_position=1,
                event_subordinal=0,
                role="user",
                content_text="Build the feature",
            ),
            RenderRecord(
                event_id="task-notification",
                order_time_us=1_700_000_000_000_002,
                source_position=2,
                event_subordinal=0,
                role="system",
                content_text='Background command "Run the checks" completed (exit code 0)',
                interaction_kind="provider_notification",
            ),
        ),
    )

    sealed = seal_render_object(tmp_path, claude)

    assert sealed.event_count == 3
    assert sealed.user_messages == 1
    assert sealed.first_user_message_preview == "Build the feature"
    assert sealed.last_visible_text_preview == "Build the feature"


def test_render_object_preserves_claude_parent_uuid(tmp_path):
    base = _spec()
    spec = replace(
        base,
        provider="claude",
        records=(replace(base.records[0], parent_uuid="parent-event"),),
    )

    sealed = seal_render_object(tmp_path, spec)
    decoded = read_render_object(tmp_path, sealed.object_path, expected_object_hash=sealed.object_hash)

    assert decoded.spec.records[0].parent_uuid == "parent-event"


def test_render_object_keeps_item_facts_and_omits_them_when_absent(tmp_path):
    base = _spec()
    item = {
        "phase": "commentary",
        "phase_source": "derived",
        "intent": "Run the tests",
        "provider_time": "2026-12-10T16:20:26.000000Z",
        "command": {"name": "goal", "description": "Runs until the goal is complete.", "recognized": True},
        "goal_end": "complete",
    }
    with_item = replace(base, records=(replace(base.records[0], item=item),))
    unrecognized = replace(
        base,
        records=(replace(base.records[0], item={"command": {"name": "gaol", "recognized": False}}),),
    )
    assert decode_render_object(encode_render_object(unrecognized)) == unrecognized

    sealed = seal_render_object(tmp_path, with_item)
    decoded = read_render_object(tmp_path, sealed.object_path, expected_object_hash=sealed.object_hash)
    assert decoded.spec.records[0].item == item
    # A record without facts encodes exactly as before the field existed.
    assert b'"item"' not in encode_render_object(base)


@pytest.mark.parametrize(
    "item",
    [
        {},
        {"phase": "final"},
        {"phase": "opening", "phase_source": "native"},
        {"visibility": "partial"},
        {"intent": "  "},
        {"end_reason": "completed", "extra": "x"},
        {"provider_time": "2026-12-10T11:20:26-05:00"},
        {"provider_time": "yesterday"},
        {"command": "goal"},
        {"command": {"name": "/goal"}},
        {"command": {"name": "goal", "description": " "}},
        {"command": {"name": "goal", "extra": "x"}},
        {"command": {"name": "goal", "recognized": "yes"}},
        {"goal_end": "done"},
    ],
)
def test_render_object_rejects_unknown_item_facts(tmp_path, item):
    base = _spec()
    with pytest.raises(RenderObjectValidationError):
        encode_render_object(replace(base, records=(replace(base.records[0], item=item),)))


def test_storage_wire_derives_semantics_from_raw_when_engine_omits_field():
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=UUID("018f0c3a-7b2d-7f10-8a11-123456789abc"),
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
        range_kind="record_ordinal",
        range_start=0,
        range_end=3,
        records=(
            RawRecord(
                source_position=0,
                data=b'{"type":"user","isMeta":true,"message":{"role":"user","content":"<command-name>/effort</command-name>"}}',
            ),
            RawRecord(
                source_position=1,
                data=b'{"type":"user","message":{"role":"user","content":"Build the feature"}}',
            ),
            RawRecord(
                source_position=2,
                data=(
                    b'{"type":"user","origin":{"kind":"task-notification"},'
                    b'"message":{"role":"user","content":"<task-notification><status>completed</status>'
                    b'<summary>Background command finished</summary></task-notification>"}}'
                ),
            ),
        ),
    )
    parsed = _parse_render_spec(
        {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
            "parser_revision": "engine-parser-v2",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    "event_id": "command",
                    "order_time_us": 1,
                    "source_position": 0,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": "<command-name>/effort</command-name>",
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 0,
                },
                {
                    "event_id": "prompt",
                    "order_time_us": 2,
                    "source_position": 1,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": "Build the feature",
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "parent_uuid": "parent-event",
                    "raw_record_ordinal": 1,
                },
                {
                    "event_id": "task-notification",
                    "order_time_us": 3,
                    "source_position": 2,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": "<task-notification><status>completed</status><summary>Background command finished</summary></task-notification>",
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 2,
                },
            ],
        },
        raw_spec=raw,
        source_envelope_id="a" * 64,
    )

    assert parsed is not None
    assert [record.interaction_kind for record in parsed.records] == [
        "local_control",
        "durable_user_message",
        "provider_notification",
    ]
    assert parsed.records[2].role == "system"
    assert parsed.records[2].content_text == "Background command finished"
    assert parsed.records[1].parent_uuid == "parent-event"


def test_storage_wire_normalizes_channel_text_and_preserves_missing_user_content():
    session_id = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    text = "Please inspect the changed brake hose."
    wrapped = f'<channel source="longhouse-channel" injected_by="longhouse">\n{text}\n</channel>'
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
        range_kind="record_ordinal",
        range_start=0,
        range_end=2,
        records=(
            RawRecord(
                source_position=0,
                data=json.dumps({"type": "user", "message": {"role": "user", "content": wrapped}}).encode(),
            ),
            RawRecord(
                source_position=1,
                data=json.dumps({"type": "user", "message": {"role": "user", "content": None}}).encode(),
            ),
        ),
    )

    parsed = _parse_render_spec(
        {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
            "parser_revision": "engine-parser-v2",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    "event_id": "channel-echo",
                    "order_time_us": 1,
                    "source_position": 0,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": wrapped,
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 0,
                },
                {
                    "event_id": "missing-text",
                    "order_time_us": 2,
                    "source_position": 1,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": None,
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 1,
                },
            ],
        },
        raw_spec=raw,
        source_envelope_id="a" * 64,
    )

    assert parsed is not None
    assert parsed.records[0].role == "user"
    assert parsed.records[0].content_text == text
    assert parsed.records[1].content_text is None
    assert b"longhouse-channel" in raw.records[0].data


def test_storage_wire_uses_complete_raw_window_for_command_before_caveat():
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=UUID("018f0c3a-7b2d-7f10-8a11-123456789abc"),
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
        range_kind="record_ordinal",
        range_start=0,
        range_end=2,
        records=(
            RawRecord(
                source_position=0,
                data=b'{"type":"user","promptId":"prompt-effort-1","message":{"role":"user","content":"<command-name>/effort</command-name>"}}',
            ),
            RawRecord(
                source_position=1,
                data=b'{"type":"user","isMeta":true,"promptId":"prompt-effort-1","message":{"role":"user","content":"<local-command-caveat>later</local-command-caveat>"}}',
            ),
        ),
    )
    parsed = _parse_render_spec(
        {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
            "parser_revision": "engine-parser-v2",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    "event_id": "command",
                    "order_time_us": 1,
                    "source_position": 0,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": "<command-name>/effort</command-name>",
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 0,
                },
            ],
        },
        raw_spec=raw,
        source_envelope_id="a" * 64,
    )

    assert parsed is not None
    assert parsed.records[0].interaction_kind == "local_control"


def test_storage_wire_preserves_non_claude_parser_semantic_kind():
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=UUID("018f0c3a-7b2d-7f10-8a11-123456789abc"),
        provider="codex",
        opaque_source_id="history.jsonl",
        source_epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
        range_kind="record_ordinal",
        range_start=0,
        range_end=1,
        records=(RawRecord(source_position=0, data=b'{"type":"user","message":{"role":"user","content":"Build it"}}'),),
    )
    parsed = _parse_render_spec(
        {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
            "parser_revision": "engine-parser-v2",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    "event_id": "prompt",
                    "order_time_us": 1,
                    "source_position": 0,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": "Build it",
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 0,
                    "interaction_kind": "local_control",
                },
            ],
        },
        raw_spec=raw,
        source_envelope_id="a" * 64,
    )

    assert parsed is not None
    assert parsed.records[0].interaction_kind == "local_control"


def test_storage_wire_keeps_item_facts_and_reads_reasoning_from_the_parser():
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=UUID("018f0c3a-7b2d-7f10-8a11-123456789abc"),
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
        range_kind="byte_offset",
        range_start=0,
        range_end=200,
        records=(
            RawRecord(
                source_position=0,
                data=b'{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"","signature":"s"}],"stop_reason":"tool_use"}}',
            ),
        ),
    )
    base = {
        "order_time_us": 1,
        "source_position": 0,
        "raw_record_ordinal": 0,
        "tool_name": None,
        "tool_input_json": None,
        "tool_output_text": None,
        "tool_call_id": None,
        "thread_id": None,
        "branch_kind": None,
    }
    parsed = _parse_render_spec(
        {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
            "parser_revision": "engine-parser-v3",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    **base,
                    "event_id": "thinking",
                    "event_subordinal": 0,
                    "role": "system",
                    "content_text": None,
                    "item": {"kind": "reasoning", "visibility": "withheld"},
                },
                {
                    **base,
                    "event_id": "turn-end",
                    "event_subordinal": 1,
                    "role": "system",
                    "content_text": None,
                    "item": {"kind": "turn_end", "end_reason": "completed"},
                },
            ],
        },
        raw_spec=raw,
        source_envelope_id="a" * 64,
    )

    assert parsed is not None
    assert parsed.records[0].item == {"kind": "reasoning", "visibility": "withheld"}
    assert parsed.records[0].interaction_kind == "provider_reasoning"
    assert parsed.records[1].item == {"kind": "turn_end", "end_reason": "completed"}
    assert parsed.records[1].interaction_kind != "provider_reasoning"


def test_a_pi_turn_end_sharing_a_line_with_thinking_is_not_reasoning():
    """Pi asserts the turn end on the same raw line as the message's thinking part."""
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=UUID("018f0c3a-7b2d-7f10-8a11-123456789abd"),
        provider="pi",
        opaque_source_id="session.jsonl",
        source_epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abd"),
        range_kind="byte_offset",
        range_start=0,
        range_end=200,
        records=(
            RawRecord(
                source_position=0,
                data=b'{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"plan"},{"type":"text","text":"Done."}],"stopReason":"stop"}}',
            ),
        ),
    )
    base = {
        "order_time_us": 1,
        "source_position": 0,
        "raw_record_ordinal": 0,
        "tool_name": None,
        "tool_input_json": None,
        "tool_output_text": None,
        "tool_call_id": None,
        "thread_id": None,
        "branch_kind": None,
    }
    parsed = _parse_render_spec(
        {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abd",
            "parser_revision": "engine-parser-v3",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    **base,
                    "event_id": "thinking",
                    "event_subordinal": 0,
                    "role": "system",
                    "content_text": "Thinking:\nplan",
                    "item": {"kind": "reasoning", "visibility": "full"},
                },
                {
                    **base,
                    "event_id": "turn-end",
                    "event_subordinal": 1,
                    "role": "system",
                    "content_text": None,
                    "item": {"kind": "turn_end", "end_reason": "completed"},
                },
            ],
        },
        raw_spec=raw,
        source_envelope_id="b" * 64,
    )

    assert parsed is not None
    assert parsed.records[0].interaction_kind == "provider_reasoning"
    assert parsed.records[1].interaction_kind == "provider_system"


def test_storage_wire_repairs_stale_codex_provider_context_from_raw():
    content = "<environment_context>\nPWD=/Users/davidrose/git/zerg\n</environment_context>"
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=UUID("018f0c3a-7b2d-7f10-8a11-123456789abc"),
        provider="codex",
        opaque_source_id="history.jsonl",
        source_epoch=UUID("018f0c3a-7b2d-7f10-8a11-323456789abc"),
        range_kind="record_ordinal",
        range_start=0,
        range_end=1,
        records=(
            RawRecord(
                source_position=0,
                data=json.dumps(
                    {
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": "user",
                            "content": [{"type": "input_text", "text": content}],
                        },
                    }
                ).encode(),
            ),
        ),
    )
    parsed = _parse_render_spec(
        {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
            "parser_revision": "engine-parser-v2",
            "ordering_revision": "semantic-order-v2",
            "records": [
                {
                    "event_id": "codex-context",
                    "order_time_us": 1,
                    "source_position": 0,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": content,
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "thread_id": None,
                    "branch_kind": None,
                    "raw_record_ordinal": 0,
                    "interaction_kind": "durable_user_message",
                }
            ],
        },
        raw_spec=raw,
        source_envelope_id="a" * 64,
    )

    assert parsed is not None
    assert parsed.records[0].interaction_kind == "provider_system"


@pytest.mark.asyncio
async def test_multi_page_semantic_repair_uses_final_catalog_completion(monkeypatch) -> None:
    first = _spec()
    second = replace(first, source_envelope_id="b" * 64)
    objects = [
        {
            "object_id": "object-1",
            "object_path": "object-1",
            "object_hash": "hash-1",
            "source_envelope_id": first.source_envelope_id,
        },
        {
            "object_id": "object-2",
            "object_path": "object-2",
            "object_hash": "hash-2",
            "source_envelope_id": second.source_envelope_id,
        },
    ]

    class Catalog:
        def __init__(self):
            self.repairs: list[dict[str, object]] = []

        async def call(self, method, params, **_kwargs):
            if method == "storage.session.projector.read.v2":
                return {"found": True, "commit_seq": 9}
            if method == "storage.session.render_objects.list.v2":
                page = objects[0:1] if params["after_object_id"] is None else objects[1:]
                return {
                    "found": True,
                    "generation_id": str(first.render_generation),
                    "snapshot_object_count": 2,
                    "objects": page,
                    "has_more": params["after_object_id"] is None,
                }
            if method == "storage.session.semantic_projection.repair.v2":
                self.repairs.append(params)
                return {
                    "complete": len(self.repairs) == 2,
                    "updated_object_count": len(params["objects"]),
                }
            raise AssertionError(method)

    class RenderWorkers:
        async def read(self, path, expected_hash, *, lane, queue_timeout_seconds=None):
            assert lane == "background"
            spec = first if path == "object-1" else second
            return SimpleNamespace(spec=spec, object_hash=expected_hash)

    async def no_recovery(**_kwargs):
        return {}

    catalog = Catalog()
    monkeypatch.setattr(
        "zerg.services.storage_v2_semantics._load_raw_manifests",
        lambda *_args, **_kwargs: _empty_async_mapping(),
    )
    monkeypatch.setattr(
        "zerg.services.storage_v2_semantics.recover_render_interaction_kinds",
        no_recovery,
    )

    result = await repair_storage_session_semantic_projection(
        catalog=catalog,
        render_workers=RenderWorkers(),
        raw_workers=object(),
        session_id=str(first.session_id),
        owner_id="42",
        generation_id=str(first.render_generation),
    )

    assert result["pages"] == 2
    assert result["complete"] is True
    assert len(catalog.repairs) == 2


@pytest.mark.asyncio
async def test_semantic_repair_reseals_an_object_whose_kinds_change(monkeypatch) -> None:
    """Phase 6: the object itself carries the replayed kind, so readers never replay it again."""
    first = _spec()
    second = replace(first, source_envelope_id="b" * 64)
    objects = [
        {"object_id": "object-1", "object_path": "object-1", "object_hash": "hash-1", "source_envelope_id": first.source_envelope_id},
        {"object_id": "object-2", "object_path": "object-2", "object_hash": "hash-2", "source_envelope_id": second.source_envelope_id},
    ]

    class Catalog:
        def __init__(self):
            self.repairs: list[dict[str, object]] = []
            self.commits: list[dict[str, object]] = []

        async def call(self, method, params, **_kwargs):
            if method == "storage.session.projector.read.v2":
                return {"found": True, "commit_seq": 9}
            if method == "storage.session.render_objects.list.v2":
                return {
                    "found": True,
                    "generation_id": str(first.render_generation),
                    "snapshot_object_count": 2,
                    "objects": objects,
                    "has_more": False,
                }
            if method == "storage.render.host_commit.v2":
                self.commits.append(params)
                return {"current": True, "written": 1}
            if method == "storage.session.semantic_projection.repair.v2":
                self.repairs.append(params)
                return {"complete": True, "updated_object_count": len(params["objects"])}
            raise AssertionError(method)

    class RenderWorkers:
        def __init__(self):
            self.sealed = []

        async def read(self, path, expected_hash, *, lane, queue_timeout_seconds=None):
            return SimpleNamespace(spec=first if path == "object-1" else second, object_hash=expected_hash)

        async def seal(self, spec, *, lane):
            self.sealed.append(spec)
            return SimpleNamespace()

    async def recovery(**kwargs):
        # The first object's first record is a local control the stored render called durable.
        return {0: "local_control"} if kwargs["source_envelope_id"] == first.source_envelope_id else {}

    monkeypatch.setattr("zerg.services.storage_v2_semantics._load_raw_manifests", lambda *_a, **_k: _empty_async_mapping())
    monkeypatch.setattr("zerg.services.storage_v2_semantics.recover_render_interaction_kinds", recovery)
    monkeypatch.setattr("zerg.services.host_render.render_manifest", lambda spec, sealed: {"object_id": "c" * 64})

    catalog = Catalog()
    workers = RenderWorkers()
    result = await repair_storage_session_semantic_projection(
        catalog=catalog,
        render_workers=workers,
        raw_workers=object(),
        session_id=str(first.session_id),
        owner_id="42",
        generation_id=str(first.render_generation),
        replay_below=2,
    )

    assert result["complete"] is True
    assert [spec.records[0].interaction_kind for spec in workers.sealed] == ["local_control"]
    (commit,) = catalog.commits
    assert commit["objects"][0]["semantic_projection_version"] == 2
    assert commit["objects"][0]["source_envelope_id"] == first.source_envelope_id
    corrections = {item["object_id"]: item for item in catalog.repairs[0]["objects"]}
    assert set(corrections) == {"c" * 64, "object-2"}
    assert {item["semantic_projection_version"] for item in corrections.values()} == {2}


async def _empty_async_mapping():
    return {}


def _stream_fixture(count: int, *, pending: set[int], other_stream_pending: bool = False):
    """Render objects and raw manifests for one Claude stream of ``count`` envelopes."""

    raw_manifests: dict[str, dict[str, object]] = {}
    objects: list[dict[str, object]] = []
    for index in range(count):
        envelope = f"{index:064x}"
        raw_manifests[envelope] = {
            "envelope_id": envelope,
            "machine_id": "cinder",
            "provider": "claude",
            "opaque_source_id": "history.jsonl",
            "source_epoch": "epoch-1",
            # Listed out of order: the window follows the stream's ranges.
            "range_start": index * 10,
            "range_end": index * 10 + 10,
        }
        objects.append(
            {
                "object_id": f"object-{index}",
                "source_envelope_id": envelope,
                "semantic_projection_version": 0 if index in pending else 1,
                "abandoned_events": 0,
            }
        )
    other = "f" * 64
    raw_manifests[other] = {
        "envelope_id": other,
        "machine_id": "cinder",
        "provider": "claude",
        "opaque_source_id": "other.jsonl",
        "source_epoch": "epoch-1",
        "range_start": 0,
        "range_end": 10,
    }
    objects.append(
        {
            "object_id": "object-other",
            "source_envelope_id": other,
            "semantic_projection_version": 0 if other_stream_pending else 1,
            "abandoned_events": 0,
        }
    )
    return objects, dict(reversed(list(raw_manifests.items())))


@pytest.mark.parametrize(
    ("pending", "expected"),
    [
        # An appended envelope can change the two before it.
        ({7}, {5, 6, 7}),
        # An envelope landing mid-stream can change two on each side.
        ({3}, {1, 2, 3, 4, 5}),
        ({0, 7}, {0, 1, 2, 5, 6, 7}),
    ],
)
def test_semantic_repair_replays_only_the_pending_neighborhood(pending, expected):
    objects, raw_manifests = _stream_fixture(8, pending=pending)

    selected = _semantic_repair_replay_set(objects, raw_manifests=raw_manifests)

    assert selected == {f"object-{index}" for index in expected}


def test_semantic_repair_neighborhood_stays_inside_its_source_stream():
    objects, raw_manifests = _stream_fixture(4, pending=set(), other_stream_pending=True)

    assert _semantic_repair_replay_set(objects, raw_manifests=raw_manifests) == {"object-other"}


def test_semantic_repair_replays_everything_without_a_pending_object_or_manifests():
    objects, raw_manifests = _stream_fixture(4, pending=set())

    assert _semantic_repair_replay_set(objects, raw_manifests=raw_manifests) is None
    assert _semantic_repair_replay_set(_stream_fixture(4, pending={1})[0], raw_manifests={}) is None


def test_semantic_repair_treats_missing_abandoned_events_as_pending():
    objects, raw_manifests = _stream_fixture(6, pending=set())
    objects[0]["abandoned_events"] = None

    assert _semantic_repair_replay_set(objects, raw_manifests=raw_manifests) == {"object-0", "object-1", "object-2"}


@pytest.mark.asyncio
async def test_semantic_repair_reads_only_the_pending_neighborhood(monkeypatch) -> None:
    objects, raw_manifests = _stream_fixture(8, pending={7})
    base = _spec()
    for item in objects:
        item.update(object_path=item["object_id"], object_hash=f"hash-{item['object_id']}")

    class Catalog:
        def __init__(self):
            self.repairs: list[dict[str, object]] = []

        async def call(self, method, params, **_kwargs):
            if method == "storage.session.projector.read.v2":
                return {"found": True, "commit_seq": 9}
            if method == "storage.session.render_objects.list.v2":
                return {
                    "found": True,
                    "generation_id": str(base.render_generation),
                    "snapshot_object_count": len(objects),
                    "objects": objects,
                    "has_more": False,
                }
            if method == "storage.session.semantic_projection.repair.v2":
                self.repairs.append(params)
                return {"complete": True, "updated_object_count": len(params["objects"])}
            raise AssertionError(method)

    read_paths: list[str] = []

    class RenderWorkers:
        async def read(self, path, expected_hash, *, lane, queue_timeout_seconds=None):
            read_paths.append(path)
            envelope = next(item["source_envelope_id"] for item in objects if item["object_path"] == path)
            return SimpleNamespace(spec=replace(base, source_envelope_id=envelope), object_hash=expected_hash)

    async def no_recovery(**_kwargs):
        return {}

    async def manifests(*_args, **_kwargs):
        return raw_manifests

    catalog = Catalog()
    monkeypatch.setattr("zerg.services.storage_v2_semantics._load_raw_manifests", manifests)
    monkeypatch.setattr("zerg.services.storage_v2_semantics.recover_render_interaction_kinds", no_recovery)

    result = await repair_storage_session_semantic_projection(
        catalog=catalog,
        render_workers=RenderWorkers(),
        raw_workers=object(),
        session_id=str(base.session_id),
        owner_id="42",
        generation_id=str(base.render_generation),
    )

    assert result["complete"] is True
    assert sorted(read_paths) == ["object-5", "object-6", "object-7"]
    assert [item["object_id"] for item in catalog.repairs[0]["objects"]] == ["object-5", "object-6", "object-7"]


def test_render_object_rejects_unstable_semantic_order(tmp_path):
    spec = _spec()
    reversed_spec = RenderObjectSpec(
        session_id=spec.session_id,
        render_generation=spec.render_generation,
        parser_revision=spec.parser_revision,
        ordering_revision=spec.ordering_revision,
        machine_id=spec.machine_id,
        provider=spec.provider,
        opaque_source_id=spec.opaque_source_id,
        source_epoch=spec.source_epoch,
        source_envelope_id=spec.source_envelope_id,
        records=tuple(reversed(spec.records)),
    )
    with pytest.raises(RenderObjectValidationError, match="strictly ordered"):
        seal_render_object(tmp_path, reversed_spec)


def test_render_object_rejects_oversized_interaction_kind(tmp_path):
    spec = _spec()
    malformed = replace(
        spec,
        records=(replace(spec.records[0], interaction_kind="x" * 65), *spec.records[1:]),
    )

    with pytest.raises(RenderObjectValidationError, match="interaction_kind"):
        seal_render_object(tmp_path, malformed)


def test_render_object_reader_accepts_v2_without_semantic_fields():
    payload = json.loads(encode_render_object(_spec()))
    payload["format_version"] = 2
    for record in payload["records"]:
        record.pop("interaction_kind", None)

    decoded = decode_render_object(json.dumps(payload).encode("utf-8"))

    assert decoded.records[0].interaction_kind is None
    assert decoded.records[0].content_text == "Build it"


def test_storage_repair_uses_raw_durable_fact_over_stale_local_fact():
    assert _repaired_interaction_kind("local_control", "durable_user_message") == "durable_user_message"
    assert _repaired_interaction_kind("local_control", None) == "local_control"


@pytest.mark.asyncio
async def test_storage_semantics_seed_from_prior_raw_envelope(tmp_path):
    session_id = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    source_epoch = UUID("018f0c3a-7b2d-7f10-8a11-323456789abc")
    caveat = (
        b'{"type":"user","isMeta":true,"promptId":"prompt-effort-1",'
        b'"message":{"role":"user","content":"<local-command-caveat>native</local-command-caveat>"}}'
    )
    command = b'{"type":"user","promptId":"prompt-effort-1","message":{"role":"user","content":"<command-name>/effort</command-name>"}}'
    prior_raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=0,
        range_end=1,
        records=(RawRecord(source_position=0, data=caveat),),
    )
    current_raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=1,
        range_end=2,
        records=(RawRecord(source_position=1, data=command),),
    )
    prior_sealed = seal_raw_object(tmp_path, prior_raw)
    current_sealed = seal_raw_object(tmp_path, current_raw)
    render = RenderObjectSpec(
        session_id=session_id,
        render_generation=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"),
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        source_envelope_id=current_sealed.envelope_id,
        records=(
            RenderRecord(
                event_id="command",
                order_time_us=2,
                source_position=1,
                event_subordinal=0,
                role="user",
                content_text="<command-name>/effort</command-name>",
                raw_record_ordinal=0,
            ),
        ),
    )

    class RawReader:
        async def read(self, object_path, object_hash, tenant_id, **_kwargs):
            return read_raw_object(tmp_path, object_path, expected_object_hash=object_hash)

    class Catalog:
        async def call(self, method, params, *, timeout_seconds=None):
            assert method == "storage.session.raw_manifest.v2"
            assert params["session_id"] == str(session_id)
            assert timeout_seconds == 4.25
            return {
                "found": True,
                "objects": [
                    {
                        "envelope_id": prior_sealed.envelope_id,
                        "machine_id": "cinder",
                        "provider": "claude",
                        "opaque_source_id": "history.jsonl",
                        "source_epoch": str(source_epoch),
                        "range_start": 0,
                        "range_end": 1,
                        "object_path": prior_sealed.object_path,
                        "object_hash": prior_sealed.object_hash,
                        "tenant_id": "tenant-a",
                    }
                ],
                "objects_truncated": False,
            }

    enriched = await enrich_render_interaction_kinds(
        catalog=Catalog(),
        raw_workers=RawReader(),
        session_id=str(session_id),
        owner_id="42",
        raw_spec=current_raw,
        render_spec=render,
        manifest_cache={},
    )

    assert enriched.records[0].interaction_kind == "local_control"


@pytest.mark.asyncio
@pytest.mark.parametrize("deleted", (False, True))
async def test_storage_semantics_allows_missing_manifest_only_for_new_ingest(tmp_path, deleted):
    session_id = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    source_epoch = UUID("018f0c3a-7b2d-7f10-8a11-323456789abc")
    caveat = (
        b'{"type":"user","isMeta":true,"promptId":"prompt-effort-1",'
        b'"message":{"role":"user","content":"<local-command-caveat>native</local-command-caveat>"}}'
    )
    command = b'{"type":"user","promptId":"prompt-effort-1","message":{"role":"user","content":"<command-name>/effort</command-name>"}}'
    current_raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=0,
        range_end=2,
        records=(RawRecord(source_position=0, data=caveat), RawRecord(source_position=1, data=command)),
    )
    sealed = seal_raw_object(tmp_path, current_raw)
    render = RenderObjectSpec(
        session_id=session_id,
        render_generation=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"),
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        source_envelope_id=sealed.envelope_id,
        records=(
            RenderRecord(
                event_id="command",
                order_time_us=2,
                source_position=1,
                event_subordinal=0,
                role="user",
                content_text="<command-name>/effort</command-name>",
                raw_record_ordinal=1,
            ),
        ),
    )

    class Catalog:
        async def call(self, method, _params, **_kwargs):
            assert method == "storage.session.raw_manifest.v2"
            return {
                "found": False,
                "deleted": deleted,
                "objects": [],
                "objects_truncated": False,
            }

    if deleted:
        with pytest.raises(StorageV2SemanticRecoveryError, match="raw manifest"):
            await enrich_render_interaction_kinds(
                catalog=Catalog(),
                raw_workers=SimpleNamespace(),
                session_id=str(session_id),
                owner_id="42",
                raw_spec=current_raw,
                render_spec=render,
                manifest_cache={},
            )
    else:
        enriched = await enrich_render_interaction_kinds(
            catalog=Catalog(),
            raw_workers=SimpleNamespace(),
            session_id=str(session_id),
            owner_id="42",
            raw_spec=current_raw,
            render_spec=render,
            manifest_cache={},
        )
        assert enriched.records[0].interaction_kind == "local_control"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "missing_page",
    (
        {"found": True, "deleted": False, "objects": [], "objects_truncated": False},
        {"found": False, "deleted": False, "objects": [], "objects_truncated": False},
    ),
    ids=("empty_manifest", "missing_session"),
)
async def test_storage_semantic_recovery_reloads_manifest_after_transient_absence(tmp_path, missing_page):
    session_id = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    source_epoch = UUID("018f0c3a-7b2d-7f10-8a11-323456789abc")
    caveat = b'{"type":"user","isMeta":true,"uuid":"caveat-1","message":{"role":"user","content":"<local-command-caveat>native</local-command-caveat>"}}'
    command = b'{"type":"user","uuid":"command-1","parentUuid":"caveat-1","message":{"role":"user","content":"<command-name>/effort</command-name>"}}'
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=0,
        range_end=2,
        records=(RawRecord(source_position=0, data=caveat), RawRecord(source_position=1, data=command)),
    )
    sealed = seal_raw_object(tmp_path, raw)
    render = RenderObjectSpec(
        session_id=session_id,
        render_generation=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"),
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        source_envelope_id=sealed.envelope_id,
        records=(
            RenderRecord(
                event_id="command",
                order_time_us=2,
                source_position=1,
                event_subordinal=0,
                role="user",
                content_text="<command-name>/effort</command-name>",
                raw_record_ordinal=1,
            ),
        ),
    )
    cache: dict[str, dict[str, dict[str, object]]] = {}

    class Catalog:
        calls = 0

        async def call(self, method, params, **_kwargs):
            assert method == "storage.session.projector.raw_manifest.v2"
            self.calls += 1
            if self.calls == 1:
                return {**missing_page, "companion_found": False}
            return {
                "found": True,
                "companion_found": True,
                "objects": [
                    {
                        "envelope_id": sealed.envelope_id,
                        "machine_id": "cinder",
                        "provider": "claude",
                        "opaque_source_id": "history.jsonl",
                        "source_epoch": str(source_epoch),
                        "range_start": 0,
                        "range_end": 2,
                        "object_path": sealed.object_path,
                        "object_hash": sealed.object_hash,
                        "tenant_id": "tenant-a",
                    }
                ],
            }

    class RawReader:
        async def read(self, object_path, object_hash, tenant_id, **_kwargs):
            return read_raw_object(tmp_path, object_path, expected_object_hash=object_hash)

    catalog = Catalog()
    with pytest.raises(StorageV2SemanticRecoveryError, match="raw (manifest|companion)"):
        await recover_render_interaction_kinds(
            catalog=catalog,
            raw_workers=RawReader(),
            session_id=str(session_id),
            owner_id="42",
            provider="claude",
            records=render.records,
            source_envelope_id=sealed.envelope_id,
            manifest_cache=cache,
        )

    recovered = await recover_render_interaction_kinds(
        catalog=catalog,
        raw_workers=RawReader(),
        session_id=str(session_id),
        owner_id="42",
        provider="claude",
        records=render.records,
        source_envelope_id=sealed.envelope_id,
        manifest_cache=cache,
    )

    assert catalog.calls == 2
    assert recovered == {0: "local_control"}


@pytest.mark.asyncio
@pytest.mark.parametrize("command_first", (False, True))
async def test_storage_semantics_replays_current_raw_in_order(tmp_path, command_first):
    session_id = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    source_epoch = UUID("018f0c3a-7b2d-7f10-8a11-323456789abc")
    caveat = (
        b'{"type":"user","isMeta":true,"promptId":"prompt-effort-1",'
        b'"message":{"role":"user","content":"<local-command-caveat>native</local-command-caveat>"}}'
    )
    command = b'{"type":"user","promptId":"prompt-effort-1","message":{"role":"user","content":"<command-name>/effort</command-name>"}}'
    current_raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=0,
        range_end=2,
        records=(
            (RawRecord(source_position=0, data=command), RawRecord(source_position=1, data=caveat))
            if command_first
            else (RawRecord(source_position=0, data=caveat), RawRecord(source_position=1, data=command))
        ),
    )
    sealed = seal_raw_object(tmp_path, current_raw)
    render = RenderObjectSpec(
        session_id=session_id,
        render_generation=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"),
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        source_envelope_id=sealed.envelope_id,
        records=(
            RenderRecord(
                event_id="command",
                order_time_us=2,
                source_position=0 if command_first else 1,
                event_subordinal=0,
                role="user",
                content_text="<command-name>/effort</command-name>",
                raw_record_ordinal=0 if command_first else 1,
            ),
        ),
    )

    class RawReader:
        async def read(self, object_path, object_hash, tenant_id, **_kwargs):
            return read_raw_object(tmp_path, object_path, expected_object_hash=object_hash)

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "storage.session.raw_manifest.v2"
            return {"found": True, "objects": [], "objects_truncated": False}

    enriched = await enrich_render_interaction_kinds(
        catalog=Catalog(),
        raw_workers=RawReader(),
        session_id=str(session_id),
        owner_id="42",
        raw_spec=current_raw,
        render_spec=render,
        manifest_cache={},
    )

    assert enriched.records[0].interaction_kind == "local_control"


@pytest.mark.asyncio
async def test_storage_semantic_recovery_skips_full_stream_scan_without_sequence_candidates(tmp_path):
    session_id = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    source_epoch = UUID("018f0c3a-7b2d-7f10-8a11-323456789abc")
    current = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=0,
        range_end=1,
        records=(RawRecord(source_position=0, data=b'{"type":"user","message":{"role":"user","content":"hello"}}'),),
    )
    unrelated = replace(
        current,
        range_start=1,
        range_end=2,
        records=(
            RawRecord(
                source_position=1,
                data=b'{"type":"user","isMeta":true,"message":{"role":"user","content":"<local-command-caveat>x</local-command-caveat>"}}',
            ),
        ),
    )
    current_sealed = seal_raw_object(tmp_path, current)
    unrelated_sealed = seal_raw_object(tmp_path, unrelated)
    render = RenderObjectSpec(
        session_id=session_id,
        render_generation=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"),
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        source_envelope_id=current_sealed.envelope_id,
        records=(
            RenderRecord(
                event_id="message",
                order_time_us=1,
                source_position=0,
                event_subordinal=0,
                role="user",
                content_text="hello",
                interaction_kind="durable_user_message",
                raw_record_ordinal=0,
            ),
        ),
    )

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "storage.session.projector.raw_manifest.v2"
            return {
                "found": True,
                "companion_found": True,
                "objects": [
                    {
                        "envelope_id": sealed.envelope_id,
                        "machine_id": "cinder",
                        "provider": "claude",
                        "opaque_source_id": "history.jsonl",
                        "source_epoch": str(source_epoch),
                        "range_start": start,
                        "range_end": end,
                        "object_path": sealed.object_path,
                        "object_hash": sealed.object_hash,
                        "tenant_id": "tenant-a",
                    }
                    for sealed, start, end in ((current_sealed, 0, 1), (unrelated_sealed, 1, 2))
                ],
                "objects_truncated": False,
            }

    class RawReader:
        reads = 0

        async def read(self, object_path, object_hash, tenant_id, **_kwargs):
            self.reads += 1
            assert object_path == current_sealed.object_path
            return read_raw_object(tmp_path, object_path, expected_object_hash=object_hash)

    reader = RawReader()
    recovered = await recover_render_interaction_kinds(
        catalog=Catalog(),
        raw_workers=reader,
        session_id=str(session_id),
        owner_id="42",
        provider="claude",
        records=render.records,
        source_envelope_id=current_sealed.envelope_id,
        manifest_cache={},
        sequence_context_cache={},
        reclassify_sequence_controls=True,
    )

    assert reader.reads == 0
    assert recovered == {}


@pytest.mark.asyncio
async def test_storage_semantic_recovery_reclassifies_legacy_command_when_caveat_is_in_later_envelope(tmp_path):
    """A later immutable caveat must repair an earlier durable-looking command."""

    session_id = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    source_epoch = UUID("018f0c3a-7b2d-7f10-8a11-323456789abc")
    prompt_id = "prompt-effort-1"
    command = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=0,
        range_end=1,
        records=(
            RawRecord(
                source_position=0,
                data=(
                    f'{{"type":"user","promptId":"{prompt_id}",'
                    '"message":{"role":"user","content":"<command-name>/effort</command-name>"}}'
                ).encode(),
            ),
        ),
    )
    later_caveat = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=1,
        range_end=2,
        records=(
            RawRecord(
                source_position=1,
                data=(
                    f'{{"type":"user","isMeta":true,"promptId":"{prompt_id}",'
                    '"message":{"role":"user","content":"<local-command-caveat>native</local-command-caveat>"}}'
                ).encode(),
            ),
        ),
    )
    adjacent_benign = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        range_kind="record_ordinal",
        range_start=2,
        range_end=3,
        records=(
            RawRecord(
                source_position=2,
                data=b'{"type":"assistant","message":{"role":"assistant","content":"done"}}',
            ),
        ),
    )
    command_sealed = seal_raw_object(tmp_path, command)
    caveat_sealed = seal_raw_object(tmp_path, later_caveat)
    benign_sealed = seal_raw_object(tmp_path, adjacent_benign)
    render = RenderObjectSpec(
        session_id=session_id,
        render_generation=UUID("018f0c3a-7b2d-7f10-8a11-223456789abc"),
        parser_revision="engine-parser-v2",
        ordering_revision="semantic-order-v2",
        machine_id="cinder",
        provider="claude",
        opaque_source_id="history.jsonl",
        source_epoch=source_epoch,
        source_envelope_id=command_sealed.envelope_id,
        records=(
            RenderRecord(
                event_id="command",
                order_time_us=1,
                source_position=0,
                event_subordinal=0,
                role="user",
                content_text="<command-name>/effort</command-name>",
                interaction_kind="durable_user_message",
                raw_record_ordinal=0,
            ),
        ),
    )

    class RawReader:
        reads = 0

        async def read(self, object_path, object_hash, tenant_id, **_kwargs):
            self.reads += 1
            return read_raw_object(tmp_path, object_path, expected_object_hash=object_hash)

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "storage.session.projector.raw_manifest.v2"
            return {
                "found": True,
                "companion_found": True,
                "objects": [
                    {
                        "envelope_id": command_sealed.envelope_id,
                        "machine_id": "cinder",
                        "provider": "claude",
                        "opaque_source_id": "history.jsonl",
                        "source_epoch": str(source_epoch),
                        "range_start": 0,
                        "range_end": 1,
                        "object_path": command_sealed.object_path,
                        "object_hash": command_sealed.object_hash,
                        "tenant_id": "tenant-a",
                    },
                    {
                        "envelope_id": caveat_sealed.envelope_id,
                        "machine_id": "cinder",
                        "provider": "claude",
                        "opaque_source_id": "history.jsonl",
                        "source_epoch": str(source_epoch),
                        "range_start": 1,
                        "range_end": 2,
                        "object_path": caveat_sealed.object_path,
                        "object_hash": caveat_sealed.object_hash,
                        "tenant_id": "tenant-a",
                    },
                    {
                        "envelope_id": benign_sealed.envelope_id,
                        "machine_id": "cinder",
                        "provider": "claude",
                        "opaque_source_id": "history.jsonl",
                        "source_epoch": str(source_epoch),
                        "range_start": 2,
                        "range_end": 3,
                        "object_path": benign_sealed.object_path,
                        "object_hash": benign_sealed.object_hash,
                        "tenant_id": "tenant-a",
                    },
                ],
            }

    reader = RawReader()
    recovered = await recover_render_interaction_kinds(
        catalog=Catalog(),
        raw_workers=reader,
        session_id=str(session_id),
        owner_id="42",
        provider="claude",
        records=render.records,
        source_envelope_id=command_sealed.envelope_id,
        manifest_cache={},
        sequence_context_cache={},
        reclassify_sequence_controls=True,
    )

    assert recovered == {0: "local_control"}
    assert reader.reads == 3


@pytest.mark.asyncio
async def test_storage_semantic_recovery_reclassifies_a_sealed_omp_background_result(tmp_path):
    """Rows sealed before background results were served gain them at write time (backfill).

    Those render objects stored the notice under the general scaffolding kind.
    Recovery re-reads the immutable raw record, where the provider's own
    ``display`` flag is the authority, so existing sessions need no re-ingest.
    """

    fixture = Path(__file__).parent / "fixtures/omp_background_result/omp-background-job-result.jsonl"
    raw_lines = fixture.read_bytes().splitlines(keepends=True)
    starts = [sum(len(line) for line in raw_lines[:index]) for index in range(len(raw_lines))]
    session_id = UUID("018f0c3a-7b2d-7f10-8a11-123456789abc")
    source_epoch = UUID("018f0c3a-7b2d-7f10-8a11-323456789abc")
    raw = RawObjectSpec(
        tenant_id="tenant-a",
        machine_id="cinder",
        session_id=session_id,
        provider="omp",
        opaque_source_id="session.jsonl",
        source_epoch=source_epoch,
        range_kind="byte_offset",
        range_start=0,
        range_end=sum(len(line) for line in raw_lines),
        records=tuple(RawRecord(source_position=start, data=line) for start, line in zip(starts, raw_lines, strict=True)),
    )
    sealed = seal_raw_object(tmp_path, raw)
    notice_ordinal = next(index for index, line in enumerate(raw_lines) if b'"customType":"async-result"' in line)
    model_ordinal = next(index for index, line in enumerate(raw_lines) if b'"type":"model_change"' in line)
    stored = tuple(
        RenderRecord(
            event_id=event_id,
            order_time_us=order,
            source_position=starts[ordinal],
            event_subordinal=0,
            role="system",
            content_text=text,
            interaction_kind="provider_system",
            raw_record_ordinal=ordinal,
        )
        for order, (event_id, ordinal, text) in enumerate(
            (
                ("model", model_ordinal, "Model changed to openai/gpt-6-astra"),
                ("notice", notice_ordinal, "<system-notice>\nBackground job bg_1 has completed.\nSMOKE-STEP-1\n</system-notice>"),
            )
        )
    )

    class Catalog:
        async def call(self, method, params, **_kwargs):
            assert method == "storage.session.projector.raw_manifest.v2"
            return {
                "found": True,
                "companion_found": True,
                "objects": [
                    {
                        "envelope_id": sealed.envelope_id,
                        "machine_id": "cinder",
                        "provider": "omp",
                        "opaque_source_id": "session.jsonl",
                        "source_epoch": str(source_epoch),
                        "range_start": raw.range_start,
                        "range_end": raw.range_end,
                        "object_path": sealed.object_path,
                        "object_hash": sealed.object_hash,
                        "tenant_id": "tenant-a",
                    }
                ],
                "objects_truncated": False,
            }

    class RawReader:
        async def read(self, object_path, object_hash, tenant_id, **_kwargs):
            return read_raw_object(tmp_path, object_path, expected_object_hash=object_hash)

    recovered = await recover_render_interaction_kinds(
        catalog=Catalog(),
        raw_workers=RawReader(),
        session_id=str(session_id),
        owner_id="42",
        provider="omp",
        records=stored,
        source_envelope_id=sealed.envelope_id,
        manifest_cache={},
    )

    assert recovered == {0: "provider_system", 1: "provider_notification"}


@pytest.mark.asyncio
async def test_user_read_lane_decodes_in_persistent_process(tmp_path):
    sealed = seal_render_object(tmp_path, _spec())
    pool = RenderObjectWorkerPool(
        tmp_path,
        live_workers=1,
        repair_workers=1,
        user_read_workers=1,
        queue_multiplier=1,
    )
    try:
        decoded = await pool.read(sealed.object_path, sealed.object_hash, lane="user")
        assert decoded.spec == _spec()
    finally:
        await pool.close()


@pytest.mark.asyncio
async def test_identical_user_reads_share_one_inflight_decode(tmp_path, monkeypatch):
    pool = RenderObjectWorkerPool(
        tmp_path,
        live_workers=1,
        repair_workers=1,
        user_read_workers=1,
        queue_multiplier=1,
    )
    calls = 0
    started = asyncio.Event()
    release = asyncio.Event()
    decoded = SimpleNamespace(object_hash="a" * 64)

    async def slow_read(_fn, args, **_kwargs):
        nonlocal calls
        calls += 1
        _root, object_path, expected_object_hash = args
        assert object_path == "render.zst"
        assert expected_object_hash == "a" * 64
        started.set()
        await release.wait()
        return decoded

    monkeypatch.setattr(pool, "_read_with_recovery", slow_read)
    reads = [asyncio.create_task(pool.read("render.zst", "a" * 64)) for _ in range(8)]
    try:
        await started.wait()
        await asyncio.sleep(0)
        release.set()
        assert await asyncio.gather(*reads) == [decoded] * 8
        assert calls == 1
    finally:
        release.set()
        await asyncio.gather(*reads, return_exceptions=True)
        await pool.close()


@pytest.mark.asyncio
async def test_stopped_render_repair_worker_does_not_block_live_ingest(tmp_path):
    pool = RenderObjectWorkerPool(tmp_path, live_workers=1, repair_workers=1, user_read_workers=1, queue_multiplier=1)
    stopped = None
    try:
        await pool.start()
        stopped = next(iter(pool._repair_pool.executor._processes.values()))
        os.kill(stopped.pid, signal.SIGSTOP)
        with pytest.raises(RenderObjectWorkerError, match="deadline"):
            await pool.seal(_spec(), lane="repair", operation_timeout_seconds=0.05)
        live = await pool.seal(_spec(), lane="live")
        assert (await pool.read(live.object_path, live.object_hash, lane="user")).spec == _spec()
        await asyncio.to_thread(stopped.join, 3.0)
        assert child_is_gone(stopped)
        assert (await pool.seal(_spec(), lane="repair")).object_hash == live.object_hash
    finally:
        try:
            await asyncio.wait_for(pool.close(), timeout=5.0)
        finally:
            if stopped is not None and stopped.is_alive():
                stopped.kill()
                stopped.join(3.0)


@pytest.mark.parametrize("order_time_us", [MIN_ORDER_TIME_US - 1, MAX_ORDER_TIME_US + 1])
def test_seal_rejects_order_time_the_read_path_cannot_express(tmp_path, order_time_us):
    """Seal-time bounds must match read-time bounds.

    The read path turns `order_time_us` back into an aware UTC datetime, which
    only spans years 1..9999. Accepting the whole i64 at seal time minted
    objects whose events raised on read, and one such row used to 503 the whole
    detail page.
    """

    spec = _spec()
    poisoned = replace(spec, records=(replace(spec.records[0], order_time_us=order_time_us),))

    with pytest.raises(RenderObjectValidationError, match="representable timestamp range"):
        seal_render_object(tmp_path, poisoned)


@pytest.mark.parametrize("order_time_us", [MIN_ORDER_TIME_US, MAX_ORDER_TIME_US])
def test_seal_accepts_the_full_representable_order_time_range(tmp_path, order_time_us):
    spec = _spec()
    edge = replace(spec, records=(replace(spec.records[0], order_time_us=order_time_us),))

    sealed = seal_render_object(tmp_path, edge)

    assert sealed.event_count == 1
    seconds, microseconds = divmod(order_time_us, 1_000_000)
    datetime.fromtimestamp(seconds, tz=UTC).replace(microsecond=microseconds)


@pytest.mark.asyncio
async def test_rows_the_parser_classified_skip_raw_replay():
    """A row whose item facts name it reasoning or a turn end needs no raw companion read."""
    from types import SimpleNamespace

    records = (
        SimpleNamespace(
            role="system",
            content_text="Thinking:\nplan",
            interaction_kind="provider_reasoning",
            item={"kind": "reasoning", "visibility": "full"},
        ),
        SimpleNamespace(
            role="system", content_text=None, interaction_kind="provider_system", item={"kind": "turn_end", "end_reason": "completed"}
        ),
    )

    recovered = await recover_render_interaction_kinds(
        catalog=None,
        raw_workers=None,
        session_id="s",
        owner_id="42",
        provider="pi",
        records=records,
        source_envelope_id="c" * 64,
        manifest_cache={},
    )

    assert recovered == {}


def test_title_source_keeps_short_first_message_whole(tmp_path):
    sealed = seal_render_object(tmp_path, _spec())
    assert sealed.first_user_message_title_source == "Build it"
    assert sealed.first_user_message_preview == "Build it"


def test_title_source_keeps_head_and_tail_of_a_long_first_message(tmp_path):
    from dataclasses import replace

    from zerg.storage_v2.render_objects import TITLE_SOURCE_GAP
    from zerg.storage_v2.render_objects import TITLE_SOURCE_MAX_BYTES
    from zerg.storage_v2.render_objects import title_source_excerpt

    preamble = "You are a worker. Read AGENTS.md first. " * 300
    task = "TASK: make the iOS timeline stop jumping when new events arrive."
    spec = _spec()
    long_user = replace(spec.records[0], content_text=preamble + task)
    sealed = seal_render_object(tmp_path, replace(spec, records=(long_user, *spec.records[1:])))
    source = sealed.first_user_message_title_source
    assert source is not None and source.endswith(task)
    assert source.startswith(preamble[:3000])
    assert TITLE_SOURCE_GAP in source
    assert len(source) == 3000 + len(TITLE_SOURCE_GAP) + 3000
    assert len(source.encode()) <= TITLE_SOURCE_MAX_BYTES
    # The display preview is unchanged.
    assert sealed.first_user_message_preview == (preamble + task)[:500]
    assert title_source_excerpt("x" * 6000) == "x" * 6000
    assert title_source_excerpt(None) is None


@pytest.mark.asyncio
async def test_persist_rebuilt_facts_chunks_and_calls_catalog():
    from zerg.services.host_render import _persist_rebuilt_facts

    calls: list[tuple[str, dict]] = []

    class FakeCatalog:
        async def call(self, method: str, params: dict):
            calls.append((method, params))
            return {"inserted": len(params["provider_facts"])}

    fact = {
        "kind": "session.goal",
        "at": "2026-12-14T17:11:33Z",
        "source_position": 0,
        "payload": {"provider": "antigravity", "objective": "Ship it", "status": "active"},
    }
    await _persist_rebuilt_facts(FakeCatalog(), "sess-1", {"epoch-1": [fact]})  # type: ignore[arg-type]

    assert calls == [
        (
            "session.provider_facts.insert.v2",
            {
                "session_id": "sess-1",
                "source_epoch": "epoch-1",
                "provider_facts": [fact],
            },
        )
    ]
