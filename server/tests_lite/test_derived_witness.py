"""Derived capture witnesses: what the host may claim about history shipped without one.

The end-to-end flow (sweep, rebuild, served render) is in test_render_shadow.py.
These pin the derivation rules and the content check that gates replacing an
old render.
"""

from __future__ import annotations

import json
from types import SimpleNamespace

import pytest

from zerg.services.derived_witness import PROBE_FALLBACK_TIME
from zerg.services.derived_witness import ProbeFailed
from zerg.services.derived_witness import antigravity_source_format
from zerg.services.derived_witness import derive_epoch_witnesses
from zerg.services.derived_witness import json_document_conversation
from zerg.services.derived_witness import probe_agrees
from zerg.services.derived_witness import probe_request
from zerg.services.derived_witness import reset_evidence
from zerg.services.derived_witness import single_native_source
from zerg.services.render_shadow import lost_content

OPENED = "2026-09-01T10:00:00+00:00"
SESSION = "5f995c9c-17fa-4356-b1f9-e90d93847aea"


def _rows(*starts: int, provenance: str = "native", range_kind: str = "byte_offset") -> list[dict]:
    return [
        {
            "envelope_id": f"env-{start}",
            "range_start": start,
            "range_kind": range_kind,
            "provenance_kind": provenance,
            "opaque_source_id": "a",
        }
        for start in starts
    ]


def _derive(provider="claude", rows=None, witnessed=(), single_source=True, resets=None, source_format="jsonl"):
    return derive_epoch_witnesses(
        provider=provider,
        session_id=SESSION,
        epoch_opened_at=OPENED,
        rows=rows if rows is not None else _rows(0, 100, 200),
        witnessed=set(witnessed),
        single_source=single_source,
        resets=resets if resets is not None else {"env-0": {"reset": False}},
        source_format=source_format,
    )


def test_a_derived_witness_holds_only_what_the_host_stores():
    derived = _derive()
    assert derived.refused == {}
    assert derived.payloads[0] == {
        "identity": {"format": "jsonl", "location_session_id": SESSION, "codex_rollout": False},
        "fallback_time": OPENED,
    }
    # The first range's clock is stored, so its probe keeps it; a later range's is not.
    assert derived.probes[0]["fallback_time"] == OPENED
    assert derived.probes[100]["fallback_time"] == PROBE_FALLBACK_TIME
    assert {probe["identity"]["location_session_id"] for probe in derived.probes.values()} != {SESSION}
    assert _derive(provider="codex").payloads[0]["identity"]["codex_rollout"] is True


def test_a_stream_that_starts_past_byte_zero_probes_its_first_clock():
    derived = _derive(rows=_rows(322, 900), resets={})
    assert derived.probes[322]["fallback_time"] == PROBE_FALLBACK_TIME


def test_witnessed_ranges_and_other_providers_get_no_derived_witness():
    assert set(_derive(witnessed={0}).payloads) == {100, 200}
    for provider in ("cursor", "opencode", "gemini"):
        derived = _derive(provider=provider)
        assert (derived.payloads, derived.refused) == ({}, {})


def test_a_record_ordinal_or_legacy_epoch_is_refused_with_its_reason():
    derived = _derive(rows=_rows(0, 1, provenance="legacy_source_lines", range_kind="record_ordinal"))
    assert derived.payloads == {}
    assert set(derived.refused) == {0, 1}


def test_a_conversation_reset_comes_from_the_served_render_of_the_first_range():
    reset = {"reset": True, "event_id": "reset-row", "previous": "prev-id", "current": "cur-id"}
    derived = _derive(resets={"env-0": reset}, single_source=False)
    assert derived.payloads[0]["previous_provider_session_id"] == "prev-id"
    assert derived.probes[0]["previous_provider_session_id"] == "prev-id"
    # The reset row's id hashes the current conversation, taken from the served row.
    assert derived.payloads[0]["identity"]["location_session_id"] == "cur-id"
    assert derived.probes[0]["identity"]["location_session_id"] != "cur-id"
    assert derived.reset_rows == {0: "reset-row"}
    assert "previous_provider_session_id" not in derived.payloads[100]


def test_a_first_range_whose_reset_cannot_be_known_is_refused():
    no_render = _derive(resets={"env-0": None})
    no_ids = _derive(resets={"env-0": {"reset": True, "event_id": "r", "previous": None, "current": "c"}})
    several_sources = _derive(resets={"env-0": {"reset": False}}, single_source=False)
    for derived in (no_render, no_ids, several_sources):
        assert 0 in derived.refused and 0 not in derived.payloads
        assert set(derived.payloads) == {100, 200}


def test_the_same_source_id_on_two_machines_is_two_sources():
    # An opaque source id hashes the transcript's path, so two machines with
    # the same home directory name the same file the same way.
    def raw(machine: str, source: str, provenance: str = "native") -> dict:
        return {"machine_id": machine, "opaque_source_id": source, "provenance_kind": provenance}

    assert single_native_source({"raw_objects": [raw("m1", "a"), raw("m1", "a"), raw("m1", "b", "import")]})
    assert not single_native_source({"raw_objects": [raw("m1", "a"), raw("m1", "b")]})
    assert not single_native_source({"raw_objects": [raw("m1", "a"), raw("m2", "a")]})


def test_reset_evidence_reads_the_served_reset_row():
    plain = SimpleNamespace(branch_kind=None, tool_input_json=None, event_id="a")
    reset = SimpleNamespace(
        branch_kind="conversation_reset",
        tool_input_json={"previous_provider_session_id": "p", "provider_session_id": "c"},
        event_id="r",
    )
    assert reset_evidence([plain]) == {"reset": False}
    assert reset_evidence([plain, reset]) == {"reset": True, "event_id": "r", "previous": "p", "current": "c"}


def _answer(*records_by_start: tuple[int, list[dict]]) -> dict:
    return {"envelopes": [{"range_start": start, "render": {"records": records}} for start, records in records_by_start]}


def test_the_probe_accepts_only_renders_that_did_not_read_an_unstored_value():
    derived = _derive()
    row = {"event_id": "e", "order_time_us": 1}
    answer = _answer((0, [row]), (100, [row]), (200, [row]))
    probe = _answer((0, [row]), (100, [{**row, "order_time_us": 86_400_000_000}]), (200, [row]))
    verdicts = probe_agrees(answer, probe, derived)
    assert verdicts[0] is None and verdicts[200] is None
    assert verdicts[100] == "the render reads a witness value the host does not store"
    errored = {"envelopes": [{"range_start": 0, "error": "boom"}]}
    assert probe_agrees(errored, errored, derived)[0].startswith("not rebuilt: boom")
    # The engine refusing a range under the probe witness is its answer for this revision.
    assert probe_agrees(answer, {"envelopes": [{"range_start": 0, "error": "bad"}, *probe["envelopes"][1:]]}, derived)[0] == (
        "the probe failed: bad"
    )


def test_a_probe_without_an_answer_is_a_failure_to_retry_not_a_refusal():
    derived = _derive()
    row = {"event_id": "e", "order_time_us": 1}
    answer = _answer((0, [row]), (100, [row]), (200, [row]))
    with pytest.raises(ProbeFailed):
        probe_agrees(answer, {"error": "normalizer panicked"}, derived)
    with pytest.raises(ProbeFailed):
        probe_agrees(answer, _answer((0, [row])), derived)


def test_the_probe_checks_a_reset_row_against_the_served_one_and_sets_it_aside():
    derived = _derive(resets={"env-0": {"reset": True, "event_id": "served-reset", "previous": "p", "current": "c"}})
    row = {"event_id": "e", "order_time_us": 1}
    reset = {"event_id": "served-reset", "branch_kind": "conversation_reset"}
    probe_reset = {"event_id": "other-reset", "branch_kind": "conversation_reset"}
    assert probe_agrees(_answer((0, [reset, row])), _answer((0, [probe_reset, row])), derived)[0] is None
    mismatch = probe_agrees(_answer((0, [{**reset, "event_id": "wrong"}, row])), _answer((0, [probe_reset, row])), derived)
    assert mismatch[0] == "the rebuilt conversation reset is not the served one"


def test_a_probe_request_swaps_only_derived_witnesses():
    derived = _derive(witnessed={100})
    shipped = {"kind": "capture.witness", "payload": {"shipped": True}}
    other = {"kind": "step.usage", "payload": {}}
    request = {
        "epoch_opened_at": OPENED,
        "envelopes": [
            {"range_start": 0, "facts": [{"kind": "capture.witness", "payload": derived.payloads[0]}, other]},
            {"range_start": 100, "facts": [shipped]},
        ],
    }
    probed = probe_request(request, derived)
    assert probed["envelopes"][0]["facts"][0]["payload"] == derived.probes[0]
    assert probed["envelopes"][0]["facts"][1] == other
    assert probed["envelopes"][1]["facts"] == [shipped]
    assert request["envelopes"][0]["facts"][0]["payload"] == derived.payloads[0]


def _row(event_id, text=None, **fields):
    return {"event_id": event_id, "content_text": text, "tool_name": None, "tool_input_json": None, "tool_output_text": None, **fields}


def test_new_ids_roles_and_rows_are_not_a_loss_but_missing_content_is():
    served = [_row("random-1", "hello"), _row("random-2", None, tool_name="bash", tool_input_json={"command": "ls"}, role="system")]
    host = [
        _row("line-0", "hello"),
        _row("line-1-tool", None, tool_name="bash", tool_input_json={"command": "ls"}, role="assistant"),
        _row("line-1-turn-end"),
    ]
    assert lost_content(served, host) == []
    assert lost_content(served, host[1:]) == [("text", "hello")]
    assert lost_content([_row("a", "Thinking:\nplan")], [_row("a", "plan")]) == []


def test_text_an_old_parser_got_wrong_is_not_a_loss_when_the_same_row_corrects_it():
    channel = '<channel source="longhouse-channel" injected_by="longhouse">\nReply exactly OK.\n</channel>'
    notice = (
        "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n"
        '<summary>Background command "ls" completed (exit code 0)</summary>\n</task-notification>'
    )
    preamble = "[SYSTEM NOTIFICATION - NOT USER INPUT]\nThis is an automated background-task event, NOT a message from the user."
    compaction = {"kind": "compaction", "compaction": {"trigger": "auto", "pre_tokens": 167166}}
    served = [
        _row("c", channel),
        _row("n", notice),
        _row("p", preamble),
        _row("k", "Conversation compacted [trigger=auto pre_tokens=167166]"),
    ]
    host = [
        _row("c", "Reply exactly OK."),
        _row("n", 'Background command "ls" completed (exit code 0)'),
        _row("p", 'Monitor event: "queue"'),
        _row("k", "Conversation compacted", item=compaction),
    ]
    assert lost_content(served, host) == []
    # The same text on a row the host no longer has, or rewritten into something else, is lost.
    assert lost_content(served[:1], [_row("other", "Reply exactly OK.!")]) == [("text", channel)]
    assert lost_content(
        served[3:], [_row("k", "Conversation compacted", item={"kind": "compaction", "compaction": {"trigger": "manual"}})]
    ) == [("text", "Conversation compacted [trigger=auto pre_tokens=167166]")]
    assert lost_content([_row("n", "typed by hand " + notice)], [host[1]]) == [("text", "typed by hand " + notice)]


def test_an_antigravity_epoch_names_its_format_from_its_bytes():
    # A `.json` path ships whole as one record, alone in its epoch.
    document = b'[\n  {\n    "sessionId": "a",\n    "messageId": 0\n  }\n]'
    assert antigravity_source_format([document], alone=True) == "json_document"
    assert antigravity_source_format([document + b"\n"], alone=True) == "json_document"
    # A `.jsonl` path: one line per record, or several lines in one record from an old shipper.
    lines = [b'{"step_index":0}\n', b'{"step_index":1}\n']
    assert antigravity_source_format(lines, alone=True) == "jsonl"
    assert antigravity_source_format([b"".join(lines)], alone=True) == "jsonl"
    assert antigravity_source_format(lines[:1], alone=False) == "jsonl"
    # A lone line could be a one-line transcript or a minified document.
    assert antigravity_source_format(lines[:1], alone=True) is None
    assert antigravity_source_format([b'[{"sessionId":"a"}]'], alone=True) is None
    # A multi-line value that is not alone, or bytes that are neither, are not guessed at.
    assert antigravity_source_format([document], alone=False) is None
    assert antigravity_source_format([b"[\n", b"]\n"], alone=True) is None
    assert antigravity_source_format([b'[\n  {"sessionId": "a"'], alone=True) is None


def test_an_antigravity_document_is_derived_like_a_first_range():
    derived = _derive(provider="antigravity", rows=_rows(0), source_format="json_document")
    assert derived.refused == {}
    assert derived.payloads[0] == {
        "identity": {"format": "json_document", "location_session_id": SESSION, "codex_rollout": False},
        "fallback_time": OPENED,
    }
    assert derived.probes[0]["fallback_time"] == OPENED
    assert derived.probes[0]["identity"]["location_session_id"] != SESSION
    assert derived.media_unknown
    assert not _derive(provider="claude").media_unknown


def test_an_antigravity_epoch_whose_format_is_unknown_is_refused():
    derived = _derive(provider="antigravity", rows=_rows(0), source_format=None)
    assert derived.payloads == {}
    assert derived.refused == {0: "a lone one-line record may be a JSON document or a transcript"}


def test_an_antigravity_render_that_names_an_unknown_image_is_refused():
    derived = _derive(provider="antigravity")
    row = {"event_id": "e", "order_time_us": 1, "tool_output_text": "ok"}
    note = {**row, "tool_output_text": "ok\n[image unavailable: step_3_media_0.png]"}
    answer = _answer((0, [row]), (100, [note]), (200, [row]))
    verdicts = probe_agrees(answer, answer, derived)
    assert verdicts[0] is None and verdicts[200] is None
    assert verdicts[100] == "the render names an image whose file the host does not know"
    # Only the Antigravity parser writes that note; the same text elsewhere is content.
    claude = _derive(provider="claude")
    assert probe_agrees(answer, answer, claude)[100] is None


def test_a_json_document_names_its_conversation_as_the_parser_does():
    first = "6331fc8d-cbda-4386-8309-453808b3518d"
    other = "14ab1d5f-4440-4744-80c3-2960f207717f"
    logs = json.dumps([{"messageId": 0, "type": "user"}, {"sessionId": first, "messageId": 0}, {"sessionId": other, "messageId": 0}])
    assert json_document_conversation(logs.encode()) == first
    assert json_document_conversation(json.dumps({"sessionId": first, "messages": []}).encode()) == first
    # Wherever the parser could name it otherwise (by its location), nothing is claimed.
    for document in (
        json.dumps([{"sessionId": "not-a-uuid"}, {"sessionId": first}]),
        json.dumps([{"sessionId": 7}]),
        json.dumps([{"type": "user"}]),
        json.dumps([1, {"sessionId": first}]),
        f'{{"sessionId": "{first}", "sessionId": "{other}"}}',
        f'[{{"sessionId": "{first}", "x": NaN}}]',
        "[{",
    ):
        assert json_document_conversation(document.encode()) is None, document


def test_several_documents_of_one_conversation_derive_their_first_range():
    several = _derive(provider="antigravity", rows=_rows(0), source_format="json_document", single_source=False)
    assert several.refused == {0: "a later transcript of the session may have reset the conversation"}
    known = derive_epoch_witnesses(
        provider="antigravity",
        session_id=SESSION,
        epoch_opened_at=OPENED,
        rows=_rows(0),
        witnessed=set(),
        single_source=False,
        resets={"env-0": {"reset": False}},
        source_format="json_document",
        one_conversation=True,
    )
    assert known.refused == {} and "previous_provider_session_id" not in known.payloads[0]
