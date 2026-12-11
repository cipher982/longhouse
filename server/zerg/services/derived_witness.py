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

Derived witnesses are never stored. They are computed when a rebuild runs and
travel only inside the normalizer request, so `capture.*` facts stay what a
laptop captured.
"""

from __future__ import annotations

import hashlib
import json
import uuid
from dataclasses import dataclass
from dataclasses import field
from typing import Any

DERIVED_WITNESS_PROVIDERS = frozenset({"claude", "codex", "omp", "pi"})
PROBE_FALLBACK_TIME = "1970-01-02T00:00:00Z"
CONVERSATION_RESET = "conversation_reset"


@dataclass
class DerivedWitnesses:
    """Witness payloads for one epoch's unwitnessed envelopes, by range start."""

    payloads: dict[int, dict[str, Any]] = field(default_factory=dict)
    probes: dict[int, dict[str, Any]] = field(default_factory=dict)
    refused: dict[int, str] = field(default_factory=dict)
    # The served conversation-reset row id each range's rebuild must reproduce.
    reset_rows: dict[int, str] = field(default_factory=dict)


def single_native_source(inputs: dict[str, Any]) -> bool:
    """Whether every native transcript of the session is one source.

    A source is a machine's transcript: the opaque id hashes only the path, so
    two machines with the same home directory give one file the same id.
    """
    sources = {(row["machine_id"], row["opaque_source_id"]) for row in inputs["raw_objects"] if row.get("provenance_kind") == "native"}
    return len(sources) == 1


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
) -> DerivedWitnesses:
    """Derive a witness for each unwitnessed envelope of one epoch.

    `rows` are the epoch's raw objects in range order; `witnessed` the range
    starts that carry a real witness; `resets` the reset evidence of the
    served render of each unwitnessed range at byte 0 (None: nothing served).
    """
    derived = DerivedWitnesses()
    if provider not in DERIVED_WITNESS_PROVIDERS or not rows:
        return derived
    if any(row.get("provenance_kind") != "native" or row["range_kind"] != "byte_offset" for row in rows):
        for row in rows:
            if row["range_start"] not in witnessed:
                derived.refused[row["range_start"]] = "not a provider transcript stored by byte range"
        return derived
    stream_starts_at_zero = rows[0]["range_start"] == 0
    probe_location = str(uuid.uuid5(uuid.NAMESPACE_URL, f"longhouse:derived-witness-probe:{session_id}"))
    for row in rows:
        start = row["range_start"]
        if start in witnessed:
            continue
        identity = {"format": "jsonl", "location_session_id": session_id, "codex_rollout": provider == "codex"}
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
            elif not single_source:
                derived.refused[start] = "a later transcript of the session may have reset the conversation"
                continue
        derived.payloads[start] = payload
        derived.probes[start] = probe
    return derived


async def epoch_witnesses(
    *,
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
    """`derive_epoch_witnesses`, reading the reset evidence it needs from the served renders."""
    if provider not in DERIVED_WITNESS_PROVIDERS or all(row["range_start"] in witnessed for row in rows):
        return DerivedWitnesses()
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
    return derive_epoch_witnesses(
        provider=provider,
        session_id=session_id,
        epoch_opened_at=inputs["epoch_opened_at"].get(epoch, ""),
        rows=rows,
        witnessed=witnessed,
        single_source=single_source,
        resets=resets,
    )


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


def _render_key(answer: dict[str, Any], reset_row: str | None) -> str:
    """A render as compared by the probe, as a digest; a reset row checked against the served one is set aside."""
    render = answer.get("render") or {}
    records = render.get("records")
    if reset_row is not None and records is not None:
        records = [record for record in records if record.get("branch_kind") != CONVERSATION_RESET]
    encoded = json.dumps([render.get("withheld", False), records], sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(encoded).hexdigest()
