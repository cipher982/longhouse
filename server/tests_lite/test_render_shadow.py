"""Host render shadow: stored raw plus the capture witness goes to the normalizer.

The engine's own tests prove its rebuild equals the laptop render for every
fixture. These prove the host side: the sweep hands the normalizer exactly the
stored bytes and witness of each envelope, compares its answer with the stored
laptop render, records one outcome per envelope, and survives a normalizer
that errors or dies. The normalizer here is a fake speaking the worker
protocol; the real engine runs in the image and on canary.
"""

from __future__ import annotations

import asyncio
import base64
import json
import os
import stat
import subprocess
import sys
from datetime import timedelta
from pathlib import Path
from uuid import UUID
from uuid import uuid4

import pytest

from tests_lite.test_agents_storage_v2 import _InlineRenderPool
from tests_lite.test_agents_storage_v2 import _payload
from tests_lite.test_agents_storage_v2 import _storage_v2_stack
from zerg.config import get_settings
from zerg.services.render_shadow import EpochSpool
from zerg.services.render_shadow import NormalizerWorker
from zerg.services.render_shadow import read_rebuild_inputs
from zerg.services.render_shadow import remove_stale_spools
from zerg.services.render_shadow import shadow_session
from zerg.storage_v2.contracts import EnvelopeIdentity
from zerg.storage_v2.contracts import envelope_id
from zerg.storage_v2.contracts import hash_records
from zerg.storage_v2.render_objects import read_render_object

FAKE_NORMALIZER = r"""
import json, os, sys

assert sys.argv[1:] == [], sys.argv
mode = os.environ["FAKE_NORMALIZER_MODE"]
render = json.loads(os.environ["FAKE_NORMALIZER_RENDER"])
revision = os.environ.get("FAKE_NORMALIZER_REVISION", "engine-parser-v2+cursor-fake")


def say(line):
    print(json.dumps(line), flush=True)


for line in sys.stdin:
    request = json.loads(line)
    if "envelopes" not in request:
        say({"id": None, "error": "bad request: missing field", "done": True, "revision": revision})
        continue
    if mode == "die":
        sys.exit(3)
    generation = json.loads(os.environ.get("FAKE_NORMALIZER_GENERATION", "null"))
    probing = any(
        (fact["payload"].get("identity") or {}).get("location_session_id") not in (None, request["session_id"])
        for envelope in request["envelopes"]
        for fact in envelope["facts"]
        if fact["kind"] == "capture.witness"
    )
    say({"id": request["id"], "begin": True, "generation": generation, "revision": revision})
    if probing and os.environ.get("FAKE_NORMALIZER_PROBE_ERROR"):
        say({"id": request["id"], "error": "normalizer panicked", "done": True, "generation": generation, "revision": revision})
        continue
    spool = open(request["spool"], "rb").read() if request["envelopes"] else b""
    offset = 0
    count = 0
    for envelope in request["envelopes"]:
        data = b""
        for record in envelope["records"]:
            data += spool[offset : offset + record["length"]]
            offset += record["length"]
        witnessed = [fact for fact in envelope["facts"] if fact["kind"] == "capture.witness"]
        if os.environ.get("FAKE_NORMALIZER_LOG"):
            with open(os.environ["FAKE_NORMALIZER_LOG"], "a") as log:
                log.write(json.dumps({"range_start": envelope["range_start"], "epoch_opened_at": request["epoch_opened_at"], "witness": [fact["payload"] for fact in witnessed]}) + "\n")
        # A shipped witness in these tests names its format; a derived one is a full witness.
        shape = witnessed[0]["payload"].get("format") or (witnessed[0]["payload"].get("identity") or {}).get("format") if len(witnessed) == 1 else None
        answer = {"range_start": envelope["range_start"], "range_end": envelope["range_end"]}
        if data != b"hello\n" or shape not in ("codex", "claude", "jsonl"):
            say({"envelope": {**answer, "error": f"bad input {data!r} {witnessed!r}"}})
            continue
        if mode == "short":
            continue
        count += 1
        if mode == "withheld":
            say({"envelope": {**answer, "render": {"records": [], "session": {}, "media": [], "facts": [], "withheld": True}}})
            continue
        # Records given for the first range land in the range asked for.
        records = [
            dict(record, source_position=record["source_position"] + envelope["range_start"])
            if record["source_position"] < envelope["range_start"]
            else dict(record)
            for record in render
        ]
        if mode == "drift":
            records[1]["content_text"] = "WORLD"
        if mode == "renamed":
            # A newer parser's ids for the same content.
            records = [dict(record, event_id=f"line-{envelope['range_start']}-{index}") for index, record in enumerate(records)]
        if os.environ.get("FAKE_NORMALIZER_CLOCK_FROM_WITNESS"):
            # A clockless first record takes the witness clock, as the engine's carried clock does.
            from datetime import datetime
            clock = witnessed[0]["payload"].get("fallback_time", "1970-01-01T00:00:00+00:00").replace("Z", "+00:00")
            records[0]["order_time_us"] = int(datetime.fromisoformat(clock).timestamp() * 1_000_000)
            records.sort(key=lambda record: (record["order_time_us"], record["source_position"], record["event_subordinal"], record["event_id"]))
        say({"envelope": {**answer, "render": {"records": records, "session": {}, "media": [], "facts": []}}})
    say({"id": request["id"], "envelope_count": count, "done": True, "generation": generation, "elapsed_us": 1, "revision": revision})
"""


class _ShadowRenderPool(_InlineRenderPool):
    async def read(self, object_path, expected_object_hash, *, lane, queue_timeout_seconds=None, operation_timeout_seconds=None):
        assert lane in {"background", "user"}
        return read_render_object(self.root, object_path, expected_object_hash=expected_object_hash)


def _fake_normalizer(tmp_path: Path, monkeypatch, *, mode: str, render: list[dict]) -> str:
    script = tmp_path / "fake-engine"
    script.write_text(f"#!{sys.executable}\n{FAKE_NORMALIZER}")
    script.chmod(script.stat().st_mode | stat.S_IXUSR)
    monkeypatch.setenv("FAKE_NORMALIZER_MODE", mode)
    monkeypatch.setenv("FAKE_NORMALIZER_RENDER", json.dumps(render))
    return str(script)


async def _commit(
    stack,
    *,
    witnessed: bool,
    laptop_render: bool = True,
    provider: str = "codex",
    session_id: str | None = None,
    source: str | None = None,
) -> tuple[str, dict]:
    payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4(), provider=provider)
    if source is not None:
        # Its own transcript file, so several sessions share the machine.
        payload["opaque_source_id"] = source
        payload["render"]["generation_id"] = str(uuid4())
        data = base64.b64decode(payload["records"][0]["data_b64"])
        payload["expected_envelope_id"] = envelope_id(
            EnvelopeIdentity(
                tenant_id=payload["tenant_id"],
                machine_id=payload["machine_id"],
                provider=provider,
                opaque_source_id=source,
                source_epoch=UUID(payload["source_epoch"]),
                range_kind="byte_offset",
                range_start=0,
                range_end=len(data),
                record_hashes=hash_records((data,)),
            )
        )
    session_id = session_id or str(uuid4())
    payload["session_id"] = session_id
    if not laptop_render:
        payload["render"] = None
    if witnessed:
        payload["facts"] = [
            {"kind": "capture.witness", "at": "2026-07-12T12:00:00+00:00", "source_position": 0, "payload": {"format": provider}}
        ]
    response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
    assert response.status_code == 200, response.text
    return session_id, payload


async def _append(stack, first: dict) -> None:
    """Commit the same bytes again as the next range of the first envelope's epoch."""
    payload = json.loads(json.dumps(first))
    start = first["range_end"]
    data = base64.b64decode(first["records"][0]["data_b64"])
    identity = EnvelopeIdentity(
        tenant_id=payload["tenant_id"],
        machine_id=payload["machine_id"],
        provider=payload["provider"],
        opaque_source_id=payload["opaque_source_id"],
        source_epoch=UUID(payload["source_epoch"]),
        range_kind="byte_offset",
        range_start=start,
        range_end=start + len(data),
        record_hashes=hash_records((data,)),
    )
    payload.update(range_start=start, range_end=start + len(data), expected_envelope_id=envelope_id(identity))
    payload["records"][0]["source_position"] = start
    for fact in payload["facts"]:
        fact["source_position"] = start
    for record in payload["render"]["records"]:
        record["source_position"] += start
    response = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
    assert response.status_code == 200, response.text


async def _shadow(stack, worker, session_id):
    return await shadow_session(
        catalog=stack.catalog,
        raw_workers=stack.raw_workers,
        render_workers=stack.render_workers,
        worker=worker,
        session_id=session_id,
    )


@pytest.mark.asyncio
async def test_a_host_rebuild_equal_to_the_laptop_render_is_recorded_as_a_match(monkeypatch, tmp_path):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        candidates = await stack.catalog.call("render.shadow.candidates.v2", {"limit": 10, "revision": None})
        assert [row["session_id"] for row in candidates["sessions"]] == [session_id]

        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
        finally:
            await worker.close()
        assert [(row["outcome"], row["detail"], row["normalizer_revision"]) for row in results] == [
            ("match", None, "engine-parser-v2+cursor-fake")
        ]

        await stack.catalog.call("render.shadow.record.v2", {"results": results})
        assert (await stack.catalog.call("render.shadow.candidates.v2", {"limit": 10, "revision": None}))["sessions"] == []
        summary = await stack.catalog.call("render.shadow.summary.v2", {})
        assert summary["counts"] == [{"provider": "codex", "outcome": "match", "envelopes": 1, "sessions": 1}]


@pytest.mark.asyncio
async def test_a_rebuild_that_differs_names_the_first_differing_field(monkeypatch, tmp_path):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-drift-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="drift", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
        finally:
            await worker.close()
        assert [row["outcome"] for row in results] == ["mismatch"]
        assert "assistant-1" in results[0]["detail"] and "content_text" in results[0]["detail"]


@pytest.mark.asyncio
async def test_an_envelope_without_a_witness_is_classified_without_calling_the_normalizer(monkeypatch, tmp_path):
    """A provider the host derives no witness for (its parse reads the laptop's disk) keeps its laptop render."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-old-") as stack:
        session_id, _payload_unused = await _commit(stack, witnessed=False, provider="antigravity")
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="die", render=[]))
        try:
            results = await _shadow(stack, worker, session_id)
            assert worker._process is None
        finally:
            await worker.close()
        assert [(row["outcome"], row["detail"]) for row in results] == [("no_witness", None)]


async def _derived_take_over(stack, worker, session_id):
    from zerg.services.render_shadow import _take_over

    results = await _shadow(stack, worker, session_id)
    return results, await _take_over(
        catalog=stack.catalog,
        raw_workers=stack.raw_workers,
        render_workers=stack.render_workers,
        worker=worker,
        session_id=session_id,
        results=results,
    )


def _bump_host_revision(monkeypatch) -> str:
    host_generation = str(uuid4())
    monkeypatch.setenv("FAKE_NORMALIZER_REVISION", "engine-parser-v3+cursor-fake")
    monkeypatch.setenv(
        "FAKE_NORMALIZER_GENERATION",
        json.dumps({"generation_id": host_generation, "parser_revision": "engine-parser-v3", "ordering_revision": "semantic-order-v2"}),
    )
    return host_generation


@pytest.mark.asyncio
async def test_an_envelope_shipped_before_witnesses_is_rebuilt_from_a_derived_witness(monkeypatch, tmp_path):
    """Old history moves to the host render when the witness its render reads is fixed by stored evidence."""
    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    log = tmp_path / "normalizer.jsonl"
    monkeypatch.setenv("FAKE_NORMALIZER_LOG", str(log))
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-derived-") as stack:
        session_id, payload = await _commit(stack, witnessed=False, provider="codex")
        host_generation = _bump_host_revision(monkeypatch)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="renamed", render=payload["render"]["records"]))
        try:
            shadowed, results = await _derived_take_over(stack, worker, session_id)
        finally:
            await worker.close()
        assert [row["outcome"] for row in shadowed] == ["revision_skew"]
        assert [row["outcome"] for row in results] == ["host_rendered"]
        # The witness is derived from what the host stores, and its probe differs
        # only in what the host does not store.
        witnesses = [json.loads(line)["witness"][0] for line in log.read_text().splitlines()]
        derived = {
            "identity": {"format": "jsonl", "location_session_id": session_id, "codex_rollout": True},
            "fallback_time": payload["epoch_opened_at"],
        }
        assert derived in witnesses
        assert {witness["identity"]["location_session_id"] for witness in witnesses} > {session_id}
        assert {witness["fallback_time"] for witness in witnesses} == {payload["epoch_opened_at"]}
        session = (await stack.catalog.call("storage.session.read.v2", {"session_id": session_id}))["session"]
        assert session["current_render_generation"] == host_generation
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert [(event["event_id"], event["content_text"]) for event in page.json()["events"]] == [
            ("line-0-0", "hello"),
            ("line-0-1", "world"),
        ]
        # Nothing derived is stored: the session still has no capture witness.
        inputs = await read_rebuild_inputs(stack.catalog, session_id)
        assert [fact for fact in inputs["facts"] if fact["kind"] == "capture.witness"] == []


@pytest.mark.asyncio
async def test_a_derived_render_that_drops_served_content_keeps_the_served_render(monkeypatch, tmp_path):
    from zerg.services.host_render import host_rebuild_session

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-derived-lossy-") as stack:
        session_id, payload = await _commit(stack, witnessed=False, provider="claude")
        _bump_host_revision(monkeypatch)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="drift", render=payload["render"]["records"]))
        try:
            dry = await host_rebuild_session(
                catalog=stack.catalog,
                raw_workers=stack.raw_workers,
                render_workers=stack.render_workers,
                worker=worker,
                session_id=session_id,
                commit=False,
            )
            _shadowed, results = await _derived_take_over(stack, worker, session_id)
        finally:
            await worker.close()
        assert (dry["compared"], dry["derived"], dry["lossy"], dry["content_lost"]) == (1, 1, 1, 1)
        assert dry["differences"][0]["derived"] is True and dry["differences"][0]["lost"] == [["text", "world"]]
        assert [row["outcome"] for row in results] == ["revision_skew"]
        assert "kept the served render" in results[0]["detail"]
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "world"]


@pytest.mark.asyncio
async def test_a_rebuild_that_renders_nothing_does_not_promote_a_copy_of_the_served_render(monkeypatch, tmp_path):
    """Every derived envelope kept its served render: a new generation would only copy it and wake clients."""
    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-derived-noop-") as stack:
        session_id, payload = await _commit(stack, witnessed=False, provider="claude")
        before = (await stack.catalog.call("storage.session.read.v2", {"session_id": session_id}))["session"]
        host_generation = _bump_host_revision(monkeypatch)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="drift", render=payload["render"]["records"]))
        try:
            _shadowed, results = await _derived_take_over(stack, worker, session_id)
        finally:
            await worker.close()
        assert "kept the served render" in results[0]["detail"]
        after = (await stack.catalog.call("storage.session.read.v2", {"session_id": session_id}))["session"]
        assert after["current_render_generation"] == before["current_render_generation"] != host_generation


@pytest.mark.asyncio
async def test_a_probe_the_normalizer_failed_is_retried_not_refused(monkeypatch, tmp_path):
    """A probe that errored says nothing about what the render reads; the envelope is an error, retried."""
    monkeypatch.setenv("FAKE_NORMALIZER_PROBE_ERROR", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-derived-probe-error-") as stack:
        session_id, payload = await _commit(stack, witnessed=False, provider="codex")
        _bump_host_revision(monkeypatch)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
        finally:
            await worker.close()
        assert [row["outcome"] for row in results] == ["error"]
        assert "probe" in results[0]["detail"]


@pytest.mark.asyncio
async def test_a_derived_witness_is_not_used_where_the_render_reads_a_value_the_host_does_not_store(monkeypatch, tmp_path):
    """A later range's fallback clock is not stored; a render that reads it keeps its laptop render."""
    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    monkeypatch.setenv("FAKE_NORMALIZER_CLOCK_FROM_WITNESS", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-derived-probe-") as stack:
        session_id, payload = await _commit(stack, witnessed=False, provider="omp")
        payload["facts"] = []
        await _append(stack, payload)
        _bump_host_revision(monkeypatch)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=payload["render"]["records"]))
        try:
            shadowed, results = await _derived_take_over(stack, worker, session_id)
        finally:
            await worker.close()
        by_start = {row["range_start"]: row for row in results}
        # The first range's clock is the epoch's opening, which is stored.
        assert by_start[0]["outcome"] == "host_rendered"
        assert (by_start[payload["range_end"]]["outcome"], by_start[payload["range_end"]]["detail"]) == (
            "no_witness",
            "the render reads a witness value the host does not store",
        )
        assert {row["range_start"]: row["outcome"] for row in shadowed} == {0: "revision_skew", payload["range_end"]: "no_witness"}


@pytest.mark.asyncio
async def test_old_unwitnessed_envelopes_of_derivable_providers_are_answered_again(monkeypatch, tmp_path):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-derived-candidates-") as stack:
        derivable, _ = await _commit(stack, witnessed=False, provider="codex")
        other, _ = await _commit(stack, witnessed=False, provider="antigravity", source="brain.jsonl")
        rows = []
        for session_id, provider in ((derivable, "codex"), (other, "antigravity")):
            inputs = await read_rebuild_inputs(stack.catalog, session_id)
            raw = inputs["raw_objects"][0]
            rows.append(
                {
                    "envelope_id": raw["envelope_id"],
                    "session_id": session_id,
                    "provider": provider,
                    "source_epoch": raw["source_epoch"],
                    "range_start": 0,
                    "outcome": "no_witness",
                    "detail": None,
                    "normalizer_revision": "engine-parser-v2+cursor-fake",
                }
            )
        await stack.catalog.call("render.shadow.record.v2", {"results": rows})
        from zerg.catalogd.store_mixins import render_shadow as store

        monkeypatch.setattr(store, "SHADOW_SESSION_COOLDOWN", timedelta(0))

        async def listed(revision):
            return [
                row["session_id"]
                for row in (await stack.catalog.call("render.shadow.candidates.v2", {"limit": 10, "revision": revision}))["sessions"]
            ]

        # Recorded before witnesses were derived: answered again, at any revision.
        assert await listed("engine-parser-v2+cursor-fake") == [derivable]
        rows[0]["detail"] = "the render reads a witness value the host does not store"
        await stack.catalog.call("render.shadow.record.v2", {"results": rows[:1]})
        # A refusal stands until the normalizer changes.
        assert await listed("engine-parser-v2+cursor-fake") == []
        assert await listed("engine-parser-v3+cursor-fake") == [derivable]


@pytest.mark.asyncio
async def test_a_dead_normalizer_is_recorded_as_an_error_and_restarted(monkeypatch, tmp_path):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-die-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        binary = _fake_normalizer(tmp_path, monkeypatch, mode="die", render=payload["render"]["records"])
        worker = NormalizerWorker(binary)
        try:
            results = await _shadow(stack, worker, session_id)
            assert [row["outcome"] for row in results] == ["error"]
            assert "normalizer" in results[0]["detail"]

            monkeypatch.setenv("FAKE_NORMALIZER_MODE", "match")
            results = await _shadow(stack, worker, session_id)
            assert [row["outcome"] for row in results] == ["match"]
        finally:
            await worker.close()
        assert worker._process is None


def test_the_normalizer_is_only_the_engine_built_into_the_image(monkeypatch, tmp_path):
    from zerg.services import render_shadow

    monkeypatch.delenv("LONGHOUSE_NORMALIZER_BIN", raising=False)
    monkeypatch.setattr(render_shadow, "DEFAULT_BINARY", str(tmp_path / "absent"))
    monkeypatch.setenv("PATH", f"{tmp_path}{os.pathsep}{os.environ.get('PATH', '')}")
    (tmp_path / "longhouse-engine").write_text("#!/bin/sh\n")
    (tmp_path / "longhouse-engine").chmod(0o755)
    assert render_shadow.normalizer_binary() is None


@pytest.mark.asyncio
async def test_a_session_compared_recently_waits_before_its_new_envelopes_are_compared(monkeypatch, tmp_path):
    from tests_lite.test_storage_v2_provider_facts import _payload_for_source
    from zerg.catalogd.store_mixins import render_shadow as shadow_store

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-cool-") as stack:
        session_id, payload = await _commit(stack, witnessed=False)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="die", render=[]))
        try:
            await stack.catalog.call("render.shadow.record.v2", {"results": await _shadow(stack, worker, session_id)})
        finally:
            await worker.close()

        later = _payload_for_source(tenant_id=get_settings().archive_primary_tenant_id, epoch=uuid4(), opaque_source_id="later.jsonl")
        later["session_id"] = session_id
        later["render"]["generation_id"] = payload["render"]["generation_id"]
        response = await stack.client.post("/agents/storage/v2/envelopes", json=later, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text
        assert (await stack.catalog.call("render.shadow.candidates.v2", {"limit": 10, "revision": None}))["sessions"] == []

        monkeypatch.setattr(shadow_store, "SHADOW_SESSION_COOLDOWN", shadow_store.timedelta(0))
        candidates = await stack.catalog.call("render.shadow.candidates.v2", {"limit": 10, "revision": None})
        assert [row["session_id"] for row in candidates["sessions"]] == [session_id]


@pytest.mark.asyncio
async def test_a_failed_read_or_a_missing_answer_is_an_error_not_a_mismatch(monkeypatch, tmp_path):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-err-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="short", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
            assert [(row["outcome"], row["detail"]) for row in results] == [("error", "normalizer answered 0 envelopes for 1")]

            async def busy(*_args, **_kwargs):
                raise RuntimeError("raw repair queue is full")

            monkeypatch.setattr(stack.raw_workers, "read", busy)
            results = await _shadow(stack, worker, session_id)
            assert [row["outcome"] for row in results] == ["error"]
            assert "raw repair queue is full" in results[0]["detail"]
        finally:
            await worker.close()


@pytest.mark.asyncio
async def test_a_new_normalizer_revision_reopens_matches_and_errors_are_retried(monkeypatch, tmp_path):
    from zerg.catalogd.store_mixins import render_shadow as shadow_store

    monkeypatch.setattr(shadow_store, "SHADOW_SESSION_COOLDOWN", shadow_store.timedelta(0))
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-rev-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
        finally:
            await worker.close()
        assert worker.revision == "engine-parser-v2+cursor-fake"
        await stack.catalog.call("render.shadow.record.v2", {"results": results})

        async def candidates(revision):
            listed = await stack.catalog.call("render.shadow.candidates.v2", {"limit": 10, "revision": revision})
            return [row["session_id"] for row in listed["sessions"]]

        assert await candidates("engine-parser-v2+cursor-fake") == []
        assert await candidates(None) == []
        assert await candidates("next-rev") == [session_id]

        await stack.catalog.call("render.shadow.record.v2", {"results": [{**results[0], "outcome": "error"}]})
        assert await candidates("engine-parser-v2+cursor-fake") == [session_id]


@pytest.mark.asyncio
async def test_rebuild_inputs_read_in_pages_equal_one_read(monkeypatch, tmp_path):
    """A long session's inputs outgrow one 8 MiB catalogd frame (b7682871 on
    david010: 3,621 envelopes and 6,028 facts). They are read in pages, and
    the pages assemble to exactly what one big read returns."""
    from zerg.catalogd.store_mixins import render_shadow as shadow_store
    from zerg.services import render_shadow as shadow_service

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-pages-") as stack:
        session_id, first = await _commit(stack, witnessed=True)
        await _append(stack, first)
        whole = await shadow_service.read_rebuild_inputs(stack.catalog, session_id)
        assert len(whole["raw_objects"]) == 2 and len(whole["render_objects"]) == 2 and whole["facts"]

        # One row per page, whatever the row asks for.
        monkeypatch.setattr(shadow_store, "MAX_REBUILD_PAGE_BYTES", 1)
        calls: list[tuple[str, dict]] = []

        class _Counting:
            async def call(self, method, params):
                calls.append((method, params))
                return await stack.catalog.call(method, params)

        paged = await shadow_service.read_rebuild_inputs(_Counting(), session_id)
        assert paged == whole
        pages = [params for method, params in calls if method == "storage.session.rebuild_inputs.page.v2"]
        assert sum(1 for params in pages if params["section"] == "raw_objects") == 2
        assert {params["section"] for params in pages} == set(shadow_store.REBUILD_INPUT_SECTIONS)


@pytest.mark.asyncio
async def test_an_envelope_recorded_too_large_is_answered_again(monkeypatch, tmp_path):
    """An epoch of any size rebuilds now; rows recorded too large before that are owed an answer at once."""
    from zerg.catalogd.store_mixins import render_shadow as shadow_store

    monkeypatch.setattr(shadow_store, "SHADOW_SESSION_COOLDOWN", shadow_store.timedelta(0))
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-reopen-") as stack:
        session_id, _unused = await _commit(stack, witnessed=True)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=[]))
        try:
            results = await _shadow(stack, worker, session_id)
        finally:
            await worker.close()
        await stack.catalog.call(
            "render.shadow.record.v2",
            {"results": [{**row, "outcome": "too_large", "detail": "session has 23688 raw objects"} for row in results]},
        )

        async def candidates(revision):
            listed = await stack.catalog.call("render.shadow.candidates.v2", {"limit": 10, "revision": revision})
            return [row["session_id"] for row in listed["sessions"]]

        assert await candidates(results[0]["normalizer_revision"]) == [session_id]
        assert await candidates("engine-parser-v9+next") == [session_id]


@pytest.mark.asyncio
async def test_a_reply_over_the_frame_limit_backs_the_session_off_instead_of_retrying_at_once(monkeypatch, tmp_path):
    from types import SimpleNamespace

    from zerg.catalogd.client import CatalogRemoteError
    from zerg.services import render_shadow

    calls: list[tuple[str, dict]] = []

    class _Catalog:
        async def call(self, method, params):
            if method == "ping.v2":
                return {"writer_admission": {"depth": 0, "derived_depth": 0}}
            calls.append((method, params))
            if method == "render.shadow.candidates.v2":
                if sum(1 for name, _ in calls if name == method) > 2:
                    raise asyncio.CancelledError
                return {"sessions": [{"session_id": "huge"}, {"session_id": "good"}]}
            if method == "storage.session.rebuild_inputs.v2":
                if params["session_id"] == "huge":
                    raise CatalogRemoteError(
                        SimpleNamespace(
                            code="resource_exhausted",
                            message="response exceeds the catalogd frame limit",
                            retryable=False,
                            retry_after_ms=None,
                            details=None,
                        )
                    )
                return {"found": False}
            raise AssertionError(method)

    async def no_sleep(_seconds):
        return None

    monkeypatch.setattr(render_shadow.asyncio, "sleep", no_sleep)
    worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=[]))
    try:
        with pytest.raises(asyncio.CancelledError):
            await render_shadow._sweep(_Catalog(), None, None, worker)
    finally:
        await worker.close()
    inputs = [params["session_id"] for method, params in calls if method == "storage.session.rebuild_inputs.v2"]
    # Not ["huge", "huge"]: the answer cannot change by asking again.
    assert inputs == ["huge", "good", "good"]


@pytest.mark.asyncio
async def test_the_worker_learns_its_revision_from_a_probe(monkeypatch, tmp_path):
    worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=[]))
    try:
        assert await worker.probe() == "engine-parser-v2+cursor-fake"
    finally:
        await worker.close()


@pytest.mark.asyncio
async def test_a_session_whose_catalog_call_fails_waits_and_the_batch_goes_on(monkeypatch, tmp_path):
    from zerg.services import render_shadow

    calls: list[tuple[str, dict]] = []

    class _Catalog:
        async def call(self, method, params):
            if method == "ping.v2":
                return {"writer_admission": {"depth": 0, "derived_depth": 0}}
            calls.append((method, params))
            if method == "render.shadow.candidates.v2":
                if sum(1 for name, _ in calls if name == method) > 2:
                    raise asyncio.CancelledError
                return {"sessions": [{"session_id": "bad"}, {"session_id": "good"}]}
            if method == "storage.session.rebuild_inputs.v2":
                if params["session_id"] == "bad":
                    raise RuntimeError("catalog timeout")
                return {"found": False}
            raise AssertionError(method)

    async def no_sleep(_seconds):
        return None

    monkeypatch.setattr(render_shadow.asyncio, "sleep", no_sleep)
    worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=[]))
    try:
        with pytest.raises(asyncio.CancelledError):
            await render_shadow._sweep(_Catalog(), None, None, worker)
    finally:
        await worker.close()
    assert worker.revision == "engine-parser-v2+cursor-fake"
    inputs = [params["session_id"] for method, params in calls if method == "storage.session.rebuild_inputs.v2"]
    # The failing session is skipped on the next tick; the good one is not.
    assert inputs == ["bad", "good", "good"]
    listed = [params for method, params in calls if method == "render.shadow.candidates.v2"]
    assert listed[1]["limit"] == render_shadow.SWEEP_BATCH + 1


@pytest.mark.asyncio
async def test_deleting_a_session_drops_its_shadow_rows_and_late_results_are_ignored(monkeypatch, tmp_path):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-del-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="drift", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
        finally:
            await worker.close()
        await stack.catalog.call("render.shadow.record.v2", {"results": results})
        assert (await stack.catalog.call("render.shadow.summary.v2", {}))["samples"]

        await stack.catalog.call(
            "storage.session.delete.v2",
            {"session_id": session_id, "deletion_id": str(uuid4()), "reason": "test", "deleted_at": "2026-11-14T12:00:00+00:00"},
        )
        assert (await stack.catalog.call("render.shadow.summary.v2", {}))["samples"] == []

        late = await stack.catalog.call("render.shadow.record.v2", {"results": results})
        assert late["recorded"] == 0
        assert (await stack.catalog.call("render.shadow.summary.v2", {}))["counts"] == []


def test_stored_times_reach_the_engine_as_rfc3339_utc():
    from datetime import UTC
    from datetime import datetime

    from zerg.catalogd.store_mixins.render_shadow import _rfc3339

    assert _rfc3339("2026-11-14 17:56:42.158704") == "2026-11-14T17:56:42.158704+00:00"
    assert _rfc3339("2026-11-14T12:56:42-05:00") == "2026-11-14T17:56:42+00:00"
    assert _rfc3339(datetime(2026, 11, 14, 17, 56, 42, tzinfo=UTC)) == "2026-11-14T17:56:42+00:00"


@pytest.mark.asyncio
async def test_a_laptop_render_from_another_parser_revision_is_skew_not_a_mismatch(monkeypatch, tmp_path):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-shadow-skew-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        monkeypatch.setenv("FAKE_NORMALIZER_REVISION", "engine-parser-v3+cursor-fake")
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="drift", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
        finally:
            await worker.close()
        assert [(row["outcome"], row["detail"]) for row in results] == [
            ("revision_skew", "laptop engine-parser-v2 host engine-parser-v3+cursor-fake")
        ]


def test_a_laptop_render_is_comparable_when_its_revision_is_either_host_parser():
    from zerg.services.render_shadow import comparable_revisions

    assert comparable_revisions("engine-parser-v2+cursor-store-render-v8") == {"engine-parser-v2", "cursor-store-render-v8"}
    assert comparable_revisions(None) == frozenset()


@pytest.mark.asyncio
async def test_a_host_revision_bump_serves_the_host_render_from_a_host_generation(monkeypatch, tmp_path):
    """Phase 4 check: with an older engine's render stored, a host revision
    bump moves the session to a host generation built from raw, with no
    laptop release."""
    from zerg.services.render_shadow import _take_over

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-bump-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        host_generation = str(uuid4())
        monkeypatch.setenv("FAKE_NORMALIZER_REVISION", "engine-parser-v3+cursor-fake")
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps({"generation_id": host_generation, "parser_revision": "engine-parser-v3", "ordering_revision": "semantic-order-v2"}),
        )
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="drift", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
            assert [row["outcome"] for row in results] == ["revision_skew"]
            results = await _take_over(
                catalog=stack.catalog,
                raw_workers=stack.raw_workers,
                render_workers=stack.render_workers,
                worker=worker,
                session_id=session_id,
                results=results,
            )
        finally:
            await worker.close()
        assert [row["outcome"] for row in results] == ["host_rendered"]
        session = (await stack.catalog.call("storage.session.read.v2", {"session_id": session_id}))["session"]
        assert session["current_render_generation"] == host_generation
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert page.status_code == 200, page.text
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "WORLD"]


@pytest.mark.asyncio
async def test_a_host_generation_is_not_served_until_it_covers_the_current_one(monkeypatch, tmp_path):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-cover-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        envelope_id = payload["expected_envelope_id"]
        current = (await stack.catalog.call("storage.session.read.v2", {"session_id": session_id}))["session"]["current_render_generation"]
        answer = await stack.catalog.call(
            "storage.render.host_commit.v2",
            {
                "session_id": session_id,
                "generation_id": str(uuid4()),
                "parser_revision": "engine-parser-v9",
                "ordering_revision": "semantic-order-v2",
                "objects": [],
                "promote": True,
            },
        )
        assert answer["current"] is False
        assert (await stack.catalog.call("storage.session.read.v2", {"session_id": session_id}))["session"][
            "current_render_generation"
        ] == current
        assert envelope_id


@pytest.mark.asyncio
async def test_ingest_seals_the_host_render_of_a_witnessed_envelope(monkeypatch, tmp_path):
    from zerg.services.host_render import close_ingest_normalizer

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-ingest-") as stack:
        from zerg.services import render_shadow as shadow_module

        monkeypatch.setattr(
            shadow_module,
            "_context",
            {"catalog": stack.catalog, "raw_workers": stack.raw_workers, "render_workers": stack.render_workers},
        )
        laptop_records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"][
            "records"
        ]
        monkeypatch.setenv("LONGHOUSE_NORMALIZER_BIN", _fake_normalizer(tmp_path, monkeypatch, mode="drift", render=laptop_records))
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps(
                {
                    "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
                    "parser_revision": "engine-parser-v2",
                    "ordering_revision": "semantic-order-v2",
                }
            ),
        )
        try:
            session_id, _payload_sent = await _commit(stack, witnessed=True, provider="claude")
        finally:
            await close_ingest_normalizer()
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert page.status_code == 200, page.text
        # The laptop shipped "world"; the host rendered "WORLD" from raw and that is served.
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "WORLD"]
        inputs = await stack.catalog.call("storage.session.rebuild_inputs.v2", {"session_id": session_id})
        assert inputs["current_render_generation"] == "018f0c3a-7b2d-7f10-8a11-423456789abc"


@pytest.mark.asyncio
async def test_ingest_after_a_revision_bump_waits_for_the_rebuild(monkeypatch, tmp_path):
    """A new-revision generation is held until the sweep rebuilds the session's history; every session can be rebuilt."""
    from zerg.catalogd.store_mixins import storage as storage_store
    from zerg.services.host_render import close_ingest_normalizer

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-too-large-") as stack:
        from zerg.services import render_shadow as shadow_module

        monkeypatch.setattr(
            shadow_module,
            "_context",
            {"catalog": stack.catalog, "raw_workers": stack.raw_workers, "render_workers": stack.render_workers},
        )
        laptop_records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"][
            "records"
        ]
        monkeypatch.setenv("LONGHOUSE_NORMALIZER_BIN", _fake_normalizer(tmp_path, monkeypatch, mode="drift", render=laptop_records))
        first = {
            "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
            "parser_revision": "engine-parser-v2",
            "ordering_revision": "semantic-order-v2",
        }
        monkeypatch.setenv("FAKE_NORMALIZER_GENERATION", json.dumps(first))
        try:
            session_id, first_payload = await _commit(stack, witnessed=True, provider="claude")
            await close_ingest_normalizer()
            bumped = {**first, "generation_id": str(uuid4()), "parser_revision": "engine-parser-v3"}
            monkeypatch.setenv("FAKE_NORMALIZER_GENERATION", json.dumps(bumped))
            later_records = [
                {
                    **record,
                    "content_text": f"later {record['content_text']}",
                    "source_position": record["source_position"] + first_payload["range_end"],
                    "order_time_us": record["order_time_us"] + 10,
                }
                for record in laptop_records
            ]
            monkeypatch.setenv("FAKE_NORMALIZER_RENDER", json.dumps(later_records))
            await _append(stack, first_payload)
        finally:
            await close_ingest_normalizer()
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert page.status_code == 200, page.text
        served = [event["content_text"] for event in page.json()["events"]]
        # The appended render waits for the sweep's rebuild.
        assert served == ["hello", "WORLD"]
        # The held rows are counted as unserved once they are past the rebuild's normal time, and not before.
        fresh = await stack.catalog.call("storage.render.unserved.health.v2", {})
        assert (fresh["session_count"], fresh["oldest_age_seconds"]) == (0, None)
        monkeypatch.setattr(storage_store, "UNSERVED_RENDER_AFTER", timedelta(0))
        late = await stack.catalog.call("storage.render.unserved.health.v2", {})
        assert late["session_ids"] == [session_id]
        assert (late["object_count"], late["event_count"]) == (1, 2)


@pytest.mark.asyncio
async def test_ingest_keeps_the_laptop_render_of_a_provider_that_needs_its_epoch_header(monkeypatch, tmp_path):
    """Codex reads its session header from earlier in the epoch, so one envelope alone renders wrong."""
    from zerg.services.host_render import close_ingest_normalizer

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-codex-") as stack:
        from zerg.services import render_shadow as shadow_module

        monkeypatch.setattr(
            shadow_module,
            "_context",
            {"catalog": stack.catalog, "raw_workers": stack.raw_workers, "render_workers": stack.render_workers},
        )
        laptop_records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"][
            "records"
        ]
        monkeypatch.setenv("LONGHOUSE_NORMALIZER_BIN", _fake_normalizer(tmp_path, monkeypatch, mode="drift", render=laptop_records))
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps(
                {
                    "generation_id": "018f0c3a-7b2d-7f10-8a11-423456789abc",
                    "parser_revision": "engine-parser-v2",
                    "ordering_revision": "semantic-order-v2",
                }
            ),
        )
        try:
            session_id, _payload_sent = await _commit(stack, witnessed=True)
        finally:
            await close_ingest_normalizer()
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert page.status_code == 200, page.text
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "world"]


@pytest.mark.asyncio
async def test_a_witnessed_envelope_without_a_laptop_render_is_served_from_the_host_render(monkeypatch, tmp_path):
    from zerg.services.host_render import close_ingest_normalizer

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-norender-") as stack:
        from zerg.services import render_shadow as shadow_module

        monkeypatch.setattr(
            shadow_module,
            "_context",
            {"catalog": stack.catalog, "raw_workers": stack.raw_workers, "render_workers": stack.render_workers},
        )
        records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"]["records"]
        monkeypatch.setenv("LONGHOUSE_NORMALIZER_BIN", _fake_normalizer(tmp_path, monkeypatch, mode="match", render=records))
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps({"generation_id": str(uuid4()), "parser_revision": "engine-parser-v2", "ordering_revision": "semantic-order-v2"}),
        )
        capabilities = await stack.client.get("/agents/storage/v2/capabilities", headers={"X-Longhouse-Machine-Id": "cinder"})
        assert capabilities.status_code == 200, capabilities.text
        assert capabilities.json()["host_render"] is True
        try:
            session_id, _sent = await _commit(stack, witnessed=True, laptop_render=False, provider="claude")
        finally:
            await close_ingest_normalizer()
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert page.status_code == 200, page.text
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "world"]


@pytest.mark.asyncio
async def test_a_dry_rebuild_compares_host_event_counts_with_the_served_render(monkeypatch, tmp_path):
    from zerg.services.host_render import host_rebuild_session

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-dry-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps({"generation_id": str(uuid4()), "parser_revision": "engine-parser-v2", "ordering_revision": "semantic-order-v2"}),
        )
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=payload["render"]["records"]))
        try:
            result = await host_rebuild_session(
                catalog=stack.catalog,
                raw_workers=stack.raw_workers,
                render_workers=stack.render_workers,
                worker=worker,
                session_id=session_id,
                commit=False,
            )
        finally:
            await worker.close()
        assert (result["compared"], result["equal"], result["differences"]) == (1, 1, [])
        # Nothing was committed: the laptop generation still serves.
        session = (await stack.catalog.call("storage.session.read.v2", {"session_id": session_id}))["session"]
        assert session["current_render_generation"] == payload["render"]["generation_id"]


@pytest.mark.asyncio
async def test_a_host_render_replaces_a_differing_laptop_object_in_the_same_generation(monkeypatch, tmp_path):
    """Review F1: one object per (generation, envelope); the host's takes the laptop's row."""
    from zerg.services.render_shadow import _take_over

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-replace-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps(
                {
                    "generation_id": payload["render"]["generation_id"],
                    "parser_revision": "engine-parser-v2",
                    "ordering_revision": "semantic-order-v2",
                }
            ),
        )
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="drift", render=payload["render"]["records"]))
        try:
            results = await _shadow(stack, worker, session_id)
            assert [row["outcome"] for row in results] == ["mismatch"]
            results = await _take_over(
                catalog=stack.catalog,
                raw_workers=stack.raw_workers,
                render_workers=stack.render_workers,
                worker=worker,
                session_id=session_id,
                results=results,
            )
        finally:
            await worker.close()
        assert [row["outcome"] for row in results] == ["host_rendered"]
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "WORLD"]
        inputs = await read_rebuild_inputs(stack.catalog, session_id)
        assert [(row["render_source"], row["generation_id"]) for row in inputs["render_objects"]] == [
            ("host", payload["render"]["generation_id"])
        ]


@pytest.mark.asyncio
async def test_a_withheld_range_becomes_an_empty_host_object(monkeypatch, tmp_path):
    """Review F5: the host's "nothing here" replaces the laptop's render instead of leaving it served."""
    from zerg.services.host_render import host_rebuild_session

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-withheld-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps(
                {
                    "generation_id": payload["render"]["generation_id"],
                    "parser_revision": "engine-parser-v2",
                    "ordering_revision": "semantic-order-v2",
                }
            ),
        )
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="withheld", render=payload["render"]["records"]))
        try:
            await host_rebuild_session(
                catalog=stack.catalog,
                raw_workers=stack.raw_workers,
                render_workers=stack.render_workers,
                worker=worker,
                session_id=session_id,
            )
        finally:
            await worker.close()
        inputs = await read_rebuild_inputs(stack.catalog, session_id)
        assert [(row["render_source"], row["event_count"]) for row in inputs["render_objects"]] == [("host", 0)]


@pytest.mark.asyncio
async def test_a_render_filled_in_by_a_rebuild_is_ready_indexed_and_announced(monkeypatch, tmp_path):
    """Review F4: a host render that arrives after its raw does what ingest would have done."""
    import sqlite3

    from zerg.services import host_render as host_render_module
    from zerg.services.host_render import host_rebuild_session

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "0")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-late-") as stack:
        session_id, payload = await _commit(stack, witnessed=True, laptop_render=False)
        database = stack.object_root.parent / "catalog.db"
        with sqlite3.connect(database) as connection:
            assert connection.execute("select render_state from raw_objects where session_id = ?", (session_id,)).fetchone()[0] != "ready"
            before = dict(
                connection.execute("select projector, desired_revision from projector_state where session_id = ?", (session_id,)).fetchall()
            )
        woken = []
        monkeypatch.setattr(host_render_module, "_wake_clients", lambda sid, *, provider: woken.append(sid))
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps({"generation_id": str(uuid4()), "parser_revision": "engine-parser-v2", "ordering_revision": "semantic-order-v2"}),
        )
        laptop_records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"][
            "records"
        ]
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=laptop_records))
        try:
            result = await host_rebuild_session(
                catalog=stack.catalog,
                raw_workers=stack.raw_workers,
                render_workers=stack.render_workers,
                worker=worker,
                session_id=session_id,
            )
        finally:
            await worker.close()
        assert result["written"] == 1 and result["current"]
        with sqlite3.connect(database) as connection:
            assert connection.execute("select render_state from raw_objects where session_id = ?", (session_id,)).fetchone()[0] == "ready"
            after = dict(
                connection.execute("select projector, desired_revision from projector_state where session_id = ?", (session_id,)).fetchall()
            )
        from zerg.catalogd.store import storage_projectors_for_provider

        assert all(after.get(name, 0) > before.get(name, 0) for name in storage_projectors_for_provider("codex")), (before, after)
        assert woken == [session_id]
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "world"]


@pytest.mark.asyncio
async def test_a_user_row_a_rebuild_renders_links_the_send_it_was(monkeypatch, tmp_path):
    """A row only a rebuild renders (a parser fix surfacing a steer) still names its send."""
    import sqlite3

    from zerg.services.host_render import host_rebuild_session

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "0")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-link-") as stack:
        session_id, _payload_unused = await _commit(stack, witnessed=True, laptop_render=False)
        database = stack.object_root.parent / "catalog.db"
        with sqlite3.connect(database) as connection:
            # Sent a second before the row's time; ingest never saw the row.
            connection.execute(
                "insert into live_session_input_receipts (id, owner_id, session_id, provider, client_request_id, intent, status, text, created_at, updated_at)"
                " values (?, 1, ?, 'codex', 'web-steer-1', 'steer', 'delivered', 'hello', '2024-07-12 10:33:19', '2024-07-12 10:33:19')",
                (str(uuid4()), session_id),
            )
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps({"generation_id": str(uuid4()), "parser_revision": "engine-parser-v2", "ordering_revision": "semantic-order-v2"}),
        )
        laptop_records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"][
            "records"
        ]
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="match", render=laptop_records))
        try:
            result = await host_rebuild_session(
                catalog=stack.catalog,
                raw_workers=stack.raw_workers,
                render_workers=stack.render_workers,
                worker=worker,
                session_id=session_id,
            )
        finally:
            await worker.close()
        assert result["current"]
        with sqlite3.connect(database) as connection:
            linked = connection.execute(
                "select durable_event_id from live_session_input_receipts where client_request_id = 'web-steer-1'"
            ).fetchone()[0]
        assert linked == "user-1"


@pytest.mark.asyncio
async def test_a_missing_only_rebuild_replaces_laptop_renders_in_the_host_generation_once(monkeypatch, tmp_path):
    """Review Gemini F5: only a host render in the host's generation counts as done."""
    from zerg.services.host_render import host_rebuild_session

    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-missing-") as stack:
        session_id, payload = await _commit(stack, witnessed=True)
        # The host names the generation the laptop render already sits in.
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps(
                {
                    "generation_id": payload["render"]["generation_id"],
                    "parser_revision": "engine-parser-v2",
                    "ordering_revision": "semantic-order-v2",
                }
            ),
        )
        worker = NormalizerWorker(_fake_normalizer(tmp_path, monkeypatch, mode="drift", render=payload["render"]["records"]))
        context = {"catalog": stack.catalog, "raw_workers": stack.raw_workers, "render_workers": stack.render_workers}
        try:
            first = await host_rebuild_session(worker=worker, session_id=session_id, only_missing=True, **context)
            second = await host_rebuild_session(worker=worker, session_id=session_id, only_missing=True, **context)
        finally:
            await worker.close()
        assert (first["written"], second["written"]) == (1, 0)
        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "WORLD"]


def test_dropping_the_legacy_thinking_prefix_is_not_a_loss():
    from zerg.services.render_shadow import lossy_difference

    laptop = [{"event_id": "r1", "content_text": "Thinking:\nweigh the options"}]
    assert not lossy_difference(laptop, [{"event_id": "r1", "content_text": "weigh the options"}])
    assert lossy_difference(laptop, [{"event_id": "r1", "content_text": "something else"}])


def test_a_rebuild_may_add_rows_and_item_facts_but_not_lose_or_change_one():
    from zerg.services.render_shadow import RENDER_FIELDS
    from zerg.services.render_shadow import lossy_difference

    def row(event_id, text="x", item=None):
        base = dict.fromkeys(RENDER_FIELDS)
        return {**base, "event_id": event_id, "content_text": text, "item": item}

    served = [row("a"), row("b")]
    assert not lossy_difference(served, [row("a"), row("b", item={"phase": "final", "phase_source": "derived"}), row("c-turn-end")])
    assert lossy_difference(served, [row("a")])
    assert lossy_difference(served, [row("a"), row("b", text="changed")])


def test_incremental_render_shadow_candidates_tracks_new_ingests_and_completions(monkeypatch, tmp_path):
    from datetime import UTC
    from datetime import datetime
    from datetime import timedelta

    from zerg.catalogd.models import RawObject
    from zerg.catalogd.models import StorageSession
    from zerg.catalogd.schema import create_catalog_engine
    from zerg.catalogd.schema import initialize_catalog_schema
    from zerg.catalogd.store import CatalogStore
    from zerg.catalogd.store_mixins import render_shadow as rs_mixin

    monkeypatch.setattr(rs_mixin, "SHADOW_CANDIDATE_INCREMENTAL_MIN_SESSIONS", 1)
    engine = create_catalog_engine(tmp_path / "shadow-inc.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    t0 = datetime(2026, 12, 4, 1, 0, 0, tzinfo=UTC)

    def _insert_session_and_raw(session_id: str, envelope_id: str, provider: str, commit_seq: int, updated_at: datetime) -> None:
        with engine.begin() as conn:
            conn.execute(
                StorageSession.__table__.insert().values(
                    session_id=session_id,
                    tenant_id="t1",
                    owner_id=1,
                    provider=provider,
                    machine_id="dev-host",
                    raw_state="ready",
                    render_state="ready",
                    media_state="none",
                    commit_seq=commit_seq,
                    started_at=updated_at,
                    last_activity_at=updated_at,
                    created_at=updated_at,
                    updated_at=updated_at,
                )
            )
            conn.execute(
                RawObject.__table__.insert().values(
                    envelope_id=envelope_id,
                    session_id=session_id,
                    tenant_id="t1",
                    machine_id="dev-host",
                    provider=provider,
                    opaque_source_id=f"src-{session_id}",
                    source_epoch=str(uuid4()),
                    range_kind="bytes",
                    provenance_kind="transcript",
                    range_start=0,
                    range_end=10,
                    object_path=f"raw/{envelope_id}.zst",
                    object_hash="h" * 64,
                    payload_hash="p" * 64,
                    record_hashes_hash="r" * 64,
                    compressed_hash="c" * 64,
                    uncompressed_size=10,
                    compressed_size=10,
                    record_count=1,
                    render_state="ready",
                    commit_seq=commit_seq,
                    sealed_at=updated_at,
                    created_at=updated_at,
                )
            )

    try:
        sid_a, env_a = str(uuid4()), "a" * 64
        _insert_session_and_raw(sid_a, env_a, "codex", 10, t0)

        # First call populates the incremental cache via one full scan.
        first = store.list_render_shadow_candidates(limit=4, revision="rev-1")
        assert [row["session_id"] for row in first["sessions"]] == [sid_a]
        cache = getattr(store, "_shadow_candidate_cache", None)
        assert cache is not None
        first_scan_at = cache.last_full_scan_monotonic

        # Second call uses incremental watermark path (no second full scan) and picks up sid_b.
        sid_b, env_b = str(uuid4()), "b" * 64
        _insert_session_and_raw(sid_b, env_b, "claude", 20, t0 + timedelta(seconds=2))
        second = store.list_render_shadow_candidates(limit=4, revision="rev-1")
        assert [row["session_id"] for row in second["sessions"]] == [sid_b, sid_a]
        assert store._shadow_candidate_cache.last_full_scan_monotonic == first_scan_at

        # Recording a shadow result removes sid_a from candidates immediately.
        store.record_render_shadow(
            results=(
                {
                    "envelope_id": env_a,
                    "session_id": sid_a,
                    "provider": "codex",
                    "source_epoch": str(uuid4()),
                    "range_start": 0,
                    "outcome": "match",
                    "normalizer_revision": "rev-1",
                },
            )
        )
        third = store.list_render_shadow_candidates(limit=4, revision="rev-1")
        assert [row["session_id"] for row in third["sessions"]] == [sid_b]
        assert store._shadow_candidate_cache.last_full_scan_monotonic == first_scan_at

        # Bumping normalizer_revision invalidates the cache and triggers a fresh scan.
        fourth = store.list_render_shadow_candidates(limit=4, revision="rev-2")
        assert [row["session_id"] for row in fourth["sessions"]] == [sid_b]
        assert store._shadow_candidate_cache.revision == "rev-2"
    finally:
        engine.dispose()


def test_a_wheel_install_without_the_normalizer_logs_no_error(monkeypatch, caplog):
    """Only the hosted image ships the normalizer; every self-host start logged an ERROR for it."""
    import logging

    from zerg.services import render_shadow

    monkeypatch.delenv("LONGHOUSE_RENDER_SHADOW", raising=False)
    monkeypatch.delenv("LONGHOUSE_NORMALIZER_BIN", raising=False)
    monkeypatch.setattr(render_shadow, "render_shadow_enabled", lambda: True)
    monkeypatch.setattr(render_shadow, "normalizer_binary", lambda: None)

    with caplog.at_level(logging.INFO, logger=render_shadow.logger.name):
        assert render_shadow.start_render_shadow() is False
    assert [r.levelno for r in caplog.records] == [logging.INFO]

    caplog.clear()
    monkeypatch.setenv("LONGHOUSE_RENDER_SHADOW", "1")
    with caplog.at_level(logging.INFO, logger=render_shadow.logger.name):
        assert render_shadow.start_render_shadow() is False
    assert [r.levelno for r in caplog.records] == [logging.ERROR]


@pytest.mark.asyncio
async def test_ingest_retries_with_503_before_render_shadow_starts_instead_of_dropping_render(monkeypatch, tmp_path):
    """During deploy reopen before start_render_shadow() runs, reject with 503 so the engine retries instead of committing raw-only."""
    from zerg.services import render_shadow as shadow_module
    from zerg.services.host_render import close_ingest_normalizer

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    monkeypatch.setenv("LONGHOUSE_RENDER_SHADOW", "1")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-startup-") as stack:
        monkeypatch.setattr(shadow_module, "_context", None)
        records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"]["records"]
        monkeypatch.setenv("LONGHOUSE_NORMALIZER_BIN", _fake_normalizer(tmp_path, monkeypatch, mode="match", render=records))
        monkeypatch.setenv(
            "FAKE_NORMALIZER_GENERATION",
            json.dumps({"generation_id": str(uuid4()), "parser_revision": "engine-parser-v2", "ordering_revision": "semantic-order-v2"}),
        )
        payload = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4(), provider="claude")
        session_id = str(uuid4())
        payload["session_id"] = session_id
        payload["render"] = None
        payload["facts"] = [
            {"kind": "capture.witness", "at": "2026-07-12T12:00:00+00:00", "source_position": 0, "payload": {"format": "claude"}}
        ]
        try:
            # Before start_render_shadow() populates _context, ingest must return 503
            # instead of committing the raw envelope with render_state="pending".
            early = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
            assert early.status_code == 503, early.text
            assert early.json()["detail"]["code"] == "storage_lane_busy"

            inputs = await stack.catalog.call("storage.session.rebuild_inputs.v2", {"session_id": session_id})
            assert inputs == {"found": False}

            # Once start_render_shadow() sets _context, the engine's retry renders and commits cleanly.
            monkeypatch.setattr(
                shadow_module,
                "_context",
                {"catalog": stack.catalog, "raw_workers": stack.raw_workers, "render_workers": stack.render_workers},
            )
            retried = await stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
            assert retried.status_code == 200, retried.text
            assert retried.json()["render_state"] == "ready"
        finally:
            await close_ingest_normalizer()

        page = await stack.client.get(f"/agents/storage/v2/sessions/{session_id}/events")
        assert page.status_code == 200, page.text
        assert [event["content_text"] for event in page.json()["events"]] == ["hello", "world"]


@pytest.mark.asyncio
async def test_capabilities_do_not_advertise_host_render_when_render_shadow_is_disabled(monkeypatch, tmp_path):
    """If render_shadow is disabled and no rebuild context is active, capabilities must not tell engines to strip renders."""
    from zerg.services import render_shadow as shadow_module

    monkeypatch.setenv("LONGHOUSE_HOST_RENDER", "1")
    monkeypatch.setenv("LONGHOUSE_RENDER_SHADOW", "0")
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_ShadowRenderPool, prefix="lh2-host-caps-") as stack:
        monkeypatch.setattr(shadow_module, "_context", None)
        records = _payload(tenant_id=get_settings().archive_primary_tenant_id, machine_id="cinder", epoch=uuid4())["render"]["records"]
        monkeypatch.setenv("LONGHOUSE_NORMALIZER_BIN", _fake_normalizer(tmp_path, monkeypatch, mode="match", render=records))
        capabilities = await stack.client.get("/agents/storage/v2/capabilities", headers={"X-Longhouse-Machine-Id": "cinder"})
        assert capabilities.status_code == 200, capabilities.text
        assert capabilities.json()["host_render"] is False


@pytest.mark.asyncio
async def test_non_gating_startup_starts_storage_lanes_and_searchd_side_by_side(monkeypatch):
    """Post-reopen envelopes must not stall behind searchd startup, and search must not stall behind worker pool spawn."""
    from types import SimpleNamespace

    from zerg import lifespan as lifespan_module
    from zerg.services import raw_object_workers
    from zerg.services import render_object_workers
    from zerg.services import render_shadow as shadow_module
    from zerg.services import search_v2_projector
    from zerg.services import searchd_supervisor
    from zerg.services import semantic_v2_projector
    from zerg.services import storage_telemetry_snapshot

    order: list[str] = []
    searchd_started = asyncio.Event()
    render_shadow_started = asyncio.Event()

    class _DummyPool:
        def __init__(self, label: str) -> None:
            self._label = label

        async def start(self) -> None:
            order.append(self._label)
            # Times out (a worker startup failure) if searchd waits behind the pools.
            await asyncio.wait_for(searchd_started.wait(), timeout=2.0)

    async def _fake_searchd():
        order.append("searchd")
        searchd_started.set()
        # Times out (searchd degraded) if render shadow waits behind searchd.
        await asyncio.wait_for(render_shadow_started.wait(), timeout=2.0)
        return {"ok": True}

    def _fake_render_shadow():
        order.append("render_shadow")
        render_shadow_started.set()
        return True

    async def _noop_loop():
        return None

    monkeypatch.setattr(raw_object_workers, "get_raw_object_worker_pool", lambda: _DummyPool("raw_workers"))
    monkeypatch.setattr(render_object_workers, "get_render_object_worker_pool", lambda: _DummyPool("render_workers"))
    monkeypatch.setattr(shadow_module, "start_render_shadow", _fake_render_shadow)
    monkeypatch.setattr(searchd_supervisor, "start_searchd_supervisor", _fake_searchd)
    monkeypatch.setattr(semantic_v2_projector, "start_semantic_v2_projector", lambda: order.append("semantic") or True)
    monkeypatch.setattr(search_v2_projector, "start_search_v2_projector", lambda: order.append("search") or True)
    monkeypatch.setattr(lifespan_module, "_start_local_embedding_projector", lambda _app: order.append("embeddings"))
    monkeypatch.setattr(storage_telemetry_snapshot, "run_storage_telemetry_refresh_loop", _noop_loop)
    monkeypatch.setattr("zerg.services.event_loop_lag.run_event_loop_lag_sampler", _noop_loop)
    monkeypatch.setattr("zerg.speed.ledger.start_speed_ledger", lambda: None)

    app = SimpleNamespace(state=SimpleNamespace())
    await lifespan_module._start_non_gating_runtime_services(app)
    for attr in ("storage_telemetry_task", "event_loop_lag_task"):
        task = getattr(app.state, attr, None)
        if task is not None:
            await task

    assert app.state.storage_v2_workers_started is True
    assert app.state.searchd_ping == {"ok": True}
    assert order.index("raw_workers") < order.index("render_shadow")
    assert order.index("render_workers") < order.index("render_shadow")
    assert order.index("searchd") < order.index("search")


# A process that opens a spool, says where, and holds it until its stdin
# closes, then dies without removing it (a rebuild killed mid-run).
SPOOL_OWNER = r"""
import os, sys
from pathlib import Path
from zerg.services.render_shadow import EpochSpool
spool = EpochSpool(Path(sys.argv[1]))
spool.add_records([])
spool.seal()
print(spool.path, flush=True)
sys.stdin.read()
os._exit(0)
"""


def _spool_owner(directory: Path) -> tuple[subprocess.Popen, Path]:
    env = {**os.environ, "PYTHONPATH": str(Path(__file__).resolve().parents[1])}
    owner = subprocess.Popen(
        [sys.executable, "-c", SPOOL_OWNER, str(directory)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        env=env,
        text=True,
    )
    return owner, Path(owner.stdout.readline().strip())


def test_a_dead_rebuild_spool_is_removed_when_the_next_spool_opens_but_a_live_one_stays(tmp_path):
    other_process, theirs = _spool_owner(tmp_path)
    ours = EpochSpool(tmp_path)
    ours.seal()
    dead, orphan = _spool_owner(tmp_path)
    dead.stdin.close()
    assert dead.wait(timeout=30) == 0
    try:
        assert orphan.exists()
        fresh = EpochSpool(tmp_path)
        # The dead process's spool is gone at once, whatever its age; the
        # spools another live process and this one are writing or serving stay.
        assert not orphan.exists()
        assert theirs.exists() and ours.path.exists() and fresh.path.exists()
        fresh.remove()
        ours.remove()
        assert sorted(tmp_path.iterdir()) == [theirs]
    finally:
        other_process.stdin.close()
        other_process.wait(timeout=30)
    assert remove_stale_spools(tmp_path) == 1
    assert list(tmp_path.iterdir()) == []
