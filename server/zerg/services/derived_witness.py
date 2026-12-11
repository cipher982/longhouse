"""Capture witnesses for history shipped before witnesses existed.

control-plane `docs/specs/host-normalized-transcripts.md`, "Derived witnesses".

An envelope shipped before 2026-11-15 carries no `capture.witness` fact, so the
host could not rebuild it and it kept its laptop render at the parser revision
that made it. For Claude, Codex, OMP and Pi every witness field a render row
reads is either fixed by what the host stores or provably does not reach it:

- `identity.format` is JSONL for all four, and `identity.codex_rollout` is
  true exactly for Codex: every Codex transcript is a `rollout-*.jsonl`.
- `fallback_time` of a range that starts its stored stream at byte 0 is the
  epoch's opening time, which the host stores (the shipper dates the first
  range of an epoch from it).
- `previous_provider_session_id` rides only a range at byte 0. The served
  render of that range carries its conversation-reset row with both ids, or
  none. With none, a session with one transcript never changed conversation;
  a session with several cannot tell an older engine without resets from no
  reset, so that range is left alone. The reset row's id also hashes the
  current provider session id, which a Claude parse takes from the location:
  that range takes its location from the served row, and its rebuilt reset
  row must carry the served row's id.
- The rest are answered as nothing, which is what the laptop answers for
  these providers or what never reaches a render row: workspace, media files,
  Antigravity child, Cursor times and render-withheld are answered only for
  Antigravity and Cursor paths; git, subagent meta, exact binding, launch
  label and workflow run reach session facts and provider facts only.
- `identity.location_session_id` and the `fallback_time` of every later range
  are not stored. The parser copies them into a render row only as the clock
  of a clockless record or inside the id of a stand-in row (an unreadable
  line, a skipped record). Each epoch is therefore rendered twice, the second
  time with both values changed (the probe); an envelope is rebuilt only when
  the two renders are identical, so neither value reached it.

Antigravity, and the Gemini CLI documents its shipper reads as Antigravity
(legacy `logs.json` and session `.json`), read the same fields and these, which
the host does not store for old history:

- `identity.format` is not stored, and the shipper chose it from the path's
  extension, so it is read from the bytes. A JSON document ships whole as one
  record, alone in an epoch that starts at byte 0, and is one JSON value over
  several lines. JSONL lines are each a JSON object, and an old shipper put
  several in one record, so a record that is not one JSON value but opens
  with an object line is JSONL. Anything else (a one-line value alone in its
  epoch could be either) is left alone.
- A first range's conversation reset needs one more fact in a session of
  several transcripts. The laptop resets only to a different conversation, so
  when every transcript of the session is a JSON document naming the same
  conversation (its first `sessionId`, as the parser takes it), none of them
  reset it, whatever the served render's engine knew.
- `antigravity_child`, `workspace` and `git` reach session facts and provider
  facts only. The location id is also compared (a spawn result naming the
  conversation itself), which only decides a `delegation.spawn` fact.
- `media_files` maps a screenshot's URI to its bytes. Without it the parser
  appends `[image unavailable: <name>]` to the tool output of that line, so a
  derived render carrying that note may differ from the laptop's and is left
  alone; one without it read no media.

A Gemini document's clock is its epoch's opening, as every first range's is,
and it reads the location id only for a message with no session id of its own,
which the probe catches.

Derived witnesses are never stored. They are computed when a rebuild runs and
travel only inside the normalizer request, so `capture.*` facts stay what a
laptop captured.
"""

from __future__ import annotations

import hashlib
import json
import re
import uuid
from dataclasses import dataclass
from dataclasses import field
from typing import Any

DERIVED_WITNESS_PROVIDERS = frozenset({"antigravity", "claude", "codex", "omp", "pi"})
PROBE_FALLBACK_TIME = "1970-01-02T00:00:00Z"
CONVERSATION_RESET = "conversation_reset"
JSONL = "jsonl"
JSON_DOCUMENT = "json_document"
# What the Antigravity parser appends to a tool output when a screenshot's file is unknown.
IMAGE_UNAVAILABLE = "[image unavailable: "
_HYPHENATED_UUID = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")


@dataclass
class DerivedWitnesses:
    """Witness payloads for one epoch's unwitnessed envelopes, by range start."""

    payloads: dict[int, dict[str, Any]] = field(default_factory=dict)
    probes: dict[int, dict[str, Any]] = field(default_factory=dict)
    refused: dict[int, str] = field(default_factory=dict)
    # The served conversation-reset row id each range's rebuild must reproduce.
    reset_rows: dict[int, str] = field(default_factory=dict)
    # Whether a render that names an image the host cannot resolve is refused.
    media_unknown: bool = False


def single_native_source(inputs: dict[str, Any]) -> bool:
    """Whether every native transcript of the session is one source.

    A source is a machine's transcript: the opaque id hashes only the path, so
    two machines with the same home directory give one file the same id.
    """
    sources = {(row["machine_id"], row["opaque_source_id"]) for row in inputs["raw_objects"] if row.get("provenance_kind") == "native"}
    return len(sources) == 1


def antigravity_source_format(records: list[bytes], *, alone: bool) -> str | None:
    """The format an Antigravity epoch was shipped as; None when its bytes cannot tell.

    `records` are the epoch's first envelope's records, and `alone` says that
    envelope is the whole epoch and starts at byte 0.
    """
    if not records:
        return None
    first = records[0]
    if _one_json_value(first):
        if b"\n" not in first[:-1]:
            # One line: a JSONL record, unless it is a minified document alone in its epoch.
            return JSONL if len(records) > 1 or not alone else None
        return JSON_DOCUMENT if alone and len(records) == 1 else None
    opening = first.split(b"\n", 1)[0]
    try:
        return JSONL if isinstance(json.loads(opening), dict) else None
    except ValueError:
        return None


def _one_json_value(data: bytes) -> bool:
    try:
        json.loads(data)
    except ValueError:
        return False
    return True


def json_document_conversation(document: bytes) -> str | None:
    """The conversation a Gemini or legacy Antigravity JSON document names, as the parser takes it.

    The parser names a document by its `sessionId` (a `logs.json` array: the
    first message that has one) when that is a UUID, else by its location,
    which the host does not store. None whenever this reading could differ
    from the parser's: not a document the parser reads whole, a repeated key,
    a non-string `sessionId`, or an id it might not take as a UUID.
    """

    def unique(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        keys = [key for key, _ in pairs]
        if len(keys) != len(set(keys)):
            raise ValueError("repeated key")
        return dict(pairs)

    def no_constant(name: str) -> Any:
        raise ValueError(name)

    try:
        value = json.loads(document, object_pairs_hook=unique, parse_constant=no_constant)
    except ValueError:
        return None
    if isinstance(value, list):
        if not all(isinstance(message, dict) for message in value):
            return None
        named = [message["sessionId"] for message in value if message.get("sessionId") is not None]
    elif isinstance(value, dict):
        named = [value["sessionId"]] if value.get("sessionId") is not None else []
    else:
        return None
    if not named or not all(isinstance(name, str) for name in named) or not _HYPHENATED_UUID.fullmatch(named[0]):
        return None
    return named[0]


def reset_evidence(records: list[Any]) -> dict[str, Any]:
    """What a served render says about a conversation reset at its range."""
    for record in records:
        if record.branch_kind == CONVERSATION_RESET:
            data = record.tool_input_json if isinstance(record.tool_input_json, dict) else {}
            return {
                "reset": True,
                "event_id": record.event_id,
                "previous": data.get("previous_provider_session_id"),
                "current": data.get("provider_session_id"),
            }
    return {"reset": False}


def derive_epoch_witnesses(
    *,
    provider: str,
    session_id: str,
    epoch_opened_at: str,
    rows: list[dict[str, Any]],
    witnessed: set[int],
    single_source: bool,
    resets: dict[str, dict[str, Any] | None],
    source_format: str | None = JSONL,
    one_conversation: bool = False,
) -> DerivedWitnesses:
    """Derive a witness for each unwitnessed envelope of one epoch.

    `rows` are the epoch's raw objects in range order; `witnessed` the range
    starts that carry a real witness; `resets` the reset evidence of the
    served render of each unwitnessed range at byte 0 (None: nothing served);
    `source_format` the epoch's format (`antigravity_source_format`), None
    when its records cannot tell; `one_conversation` whether every transcript
    of the session is known to name one conversation, so none reset it.
    """
    derived = DerivedWitnesses(media_unknown=provider == "antigravity")
    if provider not in DERIVED_WITNESS_PROVIDERS or not rows:
        return derived

    def refuse_all(reason: str) -> DerivedWitnesses:
        for row in rows:
            if row["range_start"] not in witnessed:
                derived.refused[row["range_start"]] = reason
        return derived

    if any(row.get("provenance_kind") != "native" or row["range_kind"] != "byte_offset" for row in rows):
        return refuse_all("not a provider transcript stored by byte range")
    if source_format is None:
        return refuse_all("a lone one-line record may be a JSON document or a transcript")
    stream_starts_at_zero = rows[0]["range_start"] == 0
    probe_location = str(uuid.uuid5(uuid.NAMESPACE_URL, f"longhouse:derived-witness-probe:{session_id}"))
    for row in rows:
        start = row["range_start"]
        if start in witnessed:
            continue
        identity = {"format": source_format, "location_session_id": session_id, "codex_rollout": provider == "codex"}
        payload: dict[str, Any] = {"identity": identity, "fallback_time": epoch_opened_at}
        probe: dict[str, Any] = {
            "identity": {**identity, "location_session_id": probe_location},
            "fallback_time": epoch_opened_at if start == 0 and stream_starts_at_zero else PROBE_FALLBACK_TIME,
        }
        if start == 0:
            evidence = resets.get(row["envelope_id"])
            if evidence is None:
                derived.refused[start] = "no served render shows whether the conversation was reset"
                continue
            if evidence["reset"]:
                if not evidence.get("previous") or not evidence.get("current"):
                    derived.refused[start] = "the served reset row does not name both conversations"
                    continue
                payload["previous_provider_session_id"] = probe["previous_provider_session_id"] = evidence["previous"]
                identity["location_session_id"] = evidence["current"]
                derived.reset_rows[start] = evidence["event_id"]
            elif not (single_source or one_conversation):
                derived.refused[start] = "a later transcript of the session may have reset the conversation"
                continue
        derived.payloads[start] = payload
        derived.probes[start] = probe
    return derived


async def epoch_witnesses(
    *,
    raw_workers: Any,
    render_workers: Any,
    inputs: dict[str, Any],
    served_objects: dict[str, dict[str, Any]],
    session_id: str,
    provider: str,
    epoch: str,
    rows: list[dict[str, Any]],
    witnessed: set[int],
    single_source: bool,
    read_queue_seconds: float,
) -> DerivedWitnesses:
    """`derive_epoch_witnesses`, reading the reset evidence it needs from the served renders.

    An Antigravity epoch's format is read from its first raw object.
    """
    if provider not in DERIVED_WITNESS_PROVIDERS or all(row["range_start"] in witnessed for row in rows):
        return DerivedWitnesses()
    source_format: str | None = JSONL
    if provider == "antigravity" and rows[0]["range_kind"] == "byte_offset":
        raw = await raw_workers.read(
            rows[0]["object_path"],
            rows[0]["object_hash"],
            rows[0]["tenant_id"],
            lane="repair",
            queue_timeout_seconds=read_queue_seconds,
            operation_timeout_seconds=30.0,
        )
        source_format = antigravity_source_format(
            [record.data for record in raw.spec.records], alone=len(rows) == 1 and rows[0]["range_start"] == 0
        )
    resets: dict[str, dict[str, Any] | None] = {}
    for row in rows:
        if row["range_start"] != 0 or row["range_start"] in witnessed:
            continue
        served = served_objects.get(row["envelope_id"])
        if served is None:
            resets[row["envelope_id"]] = None
            continue
        decoded = await render_workers.read(
            served["object_path"],
            served["object_hash"],
            lane="background",
            queue_timeout_seconds=read_queue_seconds,
            operation_timeout_seconds=30.0,
        )
        resets[row["envelope_id"]] = reset_evidence(list(decoded.spec.records))
    one_conversation = False
    if source_format == JSON_DOCUMENT and not single_source and any(evidence == {"reset": False} for evidence in resets.values()):
        one_conversation = await _documents_name_one_conversation(raw_workers, inputs, read_queue_seconds)
    return derive_epoch_witnesses(
        provider=provider,
        session_id=session_id,
        epoch_opened_at=inputs["epoch_opened_at"].get(epoch, ""),
        rows=rows,
        witnessed=witnessed,
        single_source=single_source,
        resets=resets,
        source_format=source_format,
        one_conversation=one_conversation,
    )


async def _documents_name_one_conversation(raw_workers: Any, inputs: dict[str, Any], read_queue_seconds: float) -> bool:
    """Whether every native transcript of the session is one JSON document naming the same conversation."""
    named: set[str | None] = set()
    for row in inputs["raw_objects"]:
        if row.get("provenance_kind") != "native":
            continue
        if row["provider"] != "antigravity" or row["range_kind"] != "byte_offset" or row["range_start"] != 0:
            return False
        raw = await raw_workers.read(
            row["object_path"],
            row["object_hash"],
            row["tenant_id"],
            lane="repair",
            queue_timeout_seconds=read_queue_seconds,
            operation_timeout_seconds=30.0,
        )
        records = [record.data for record in raw.spec.records]
        if antigravity_source_format(records, alone=True) != JSON_DOCUMENT:
            return False
        named.add(json_document_conversation(records[0]))
    return len(named) == 1 and None not in named


def capture_with(capture: dict[tuple[str, int], dict[str, Any]], derived: DerivedWitnesses, *, epoch: str, at: str) -> dict:
    """The stored witnesses plus the derived ones, keyed as `epoch_request` reads them."""
    merged = dict(capture)
    for start, payload in derived.payloads.items():
        merged[(epoch, start)] = witness_fact(payload, source_position=start, at=at)
    return merged


def witness_fact(payload: dict[str, Any], *, source_position: int, at: str) -> dict[str, Any]:
    """A derived witness in the shape of a stored capture.witness fact."""
    return {"kind": "capture.witness", "at": at, "source_position": source_position, "payload": payload}


def probe_request(request: dict[str, Any], derived: DerivedWitnesses) -> dict[str, Any]:
    """The same epoch request with every derived witness replaced by its probe."""
    envelopes = []
    for envelope in request["envelopes"]:
        probe = derived.probes.get(envelope["range_start"])
        if probe is None:
            envelopes.append(envelope)
            continue
        facts = [fact for fact in envelope["facts"] if fact["kind"] != "capture.witness"]
        at = request["epoch_opened_at"]
        envelopes.append({**envelope, "facts": [witness_fact(probe, source_position=envelope["range_start"], at=at), *facts]})
    return {**request, "envelopes": envelopes}


class ProbeFailed(Exception):
    """The normalizer gave no probe answer for a range, so nothing is known about it.

    Unlike a refusal, which holds until the normalizer revision changes, this
    is an error the sweep retries after its cooldown.
    """


@dataclass
class ProbeKeys:
    """Each derived range's probe render reduced to a digest, or why the probe of it failed."""

    keys: dict[int, str] = field(default_factory=dict)
    refused: dict[int, str] = field(default_factory=dict)

    def add(self, answer: dict[str, Any], derived: DerivedWitnesses) -> None:
        start = int(answer.get("range_start", -1))
        if start not in derived.payloads:
            return
        if answer.get("error") or answer.get("render") is None:
            # The engine refused this range with the probe's witness: its answer
            # for this revision, as a render error is.
            self.refused[start] = f"the probe failed: {answer.get('error') or 'no render'}"[:500]
        elif derived.media_unknown and _names_unknown_image(answer):
            # The probe knows no media either, so it names the same images the render does.
            self.refused[start] = "the render names an image whose file the host does not know"
        else:
            self.keys[start] = _render_key(answer, derived.reset_rows.get(start))


async def probe_keys(worker: Any, request: dict[str, Any], derived: DerivedWitnesses) -> ProbeKeys:
    """Run the probe and keep only each derived range's digest; its renders stream past."""
    probes = ProbeKeys()
    async with worker.stream(request) as answers:
        async for answer in answers:
            probes.add(answer, derived)
    if answers.error is not None:
        raise ProbeFailed(answers.error)
    return probes


def probe_verdict(rendered: dict[str, Any] | None, probes: ProbeKeys, start: int, reset_row: str | None) -> str | None:
    """None when this derived range's render did not read a derived-only value, else why not.

    Raises `ProbeFailed` when the probe has no answer for the range.
    """
    if rendered is None or rendered.get("error") or rendered.get("render") is None:
        return f"not rebuilt: {(rendered or {}).get('error') or 'no answer'}"[:500]
    if reset_row is not None and reset_row not in {
        record.get("event_id") for record in rendered["render"].get("records") or [] if record.get("branch_kind") == CONVERSATION_RESET
    }:
        return "the rebuilt conversation reset is not the served one"
    if start in probes.refused:
        return probes.refused[start]
    if start not in probes.keys:
        raise ProbeFailed(f"the probe answered nothing for range {start}")
    if _render_key(rendered, reset_row) != probes.keys[start]:
        return "the render reads a witness value the host does not store"
    return None


def probe_agrees(answer: dict[str, Any], probe_answer: dict[str, Any], derived: DerivedWitnesses) -> dict[int, str | None]:
    """`probe_verdict` for every derived range of two whole answers."""
    if probe_answer.get("error"):
        raise ProbeFailed(str(probe_answer["error"]))
    probes = ProbeKeys()
    for item in probe_answer.get("envelopes") or []:
        probes.add(item, derived)
    renders = {int(item.get("range_start", -1)): item for item in answer.get("envelopes") or []}
    return {start: probe_verdict(renders.get(start), probes, start, derived.reset_rows.get(start)) for start in derived.payloads}


def _names_unknown_image(answer: dict[str, Any]) -> bool:
    return any(IMAGE_UNAVAILABLE in (record.get("tool_output_text") or "") for record in (answer.get("render") or {}).get("records") or [])


def _render_key(answer: dict[str, Any], reset_row: str | None) -> str:
    """A render as compared by the probe, as a digest; a reset row checked against the served one is set aside."""
    render = answer.get("render") or {}
    records = render.get("records")
    if reset_row is not None and records is not None:
        records = [record for record in records if record.get("branch_kind") != CONVERSATION_RESET]
    encoded = json.dumps([render.get("withheld", False), records], sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(encoded).hexdigest()
