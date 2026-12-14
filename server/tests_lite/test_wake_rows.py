"""The rows an ingest wake carries are exactly what a read at that revision returns.

Drives the real ingest path (a CatalogDaemon, raw workers, envelope POSTs),
takes the rows the wake carried (zerg/services/wake_rows.py), applies them the
way the web client does (useAgentSessions.applyWakeRows) to the rows a read
returned before the commit, and compares the result with a read after it:
same ids, order and every served field. A commit whose rows a read might show
differently carries none and says why.
"""

from __future__ import annotations

import base64
import json
from datetime import UTC
from datetime import datetime
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest

import zerg.routers.agents_storage_v2 as storage_router
from tests_lite.test_agents_storage_v2 import _InlineRenderPool
from tests_lite.test_agents_storage_v2 import _storage_v2_stack
from zerg.config import get_settings
from zerg.services import storage_v2_workspace
from zerg.services.transcript_lite import lite_projection
from zerg.services.wake_rows import wake_rows_store
from zerg.storage_v2.contracts import EnvelopeIdentity
from zerg.storage_v2.contracts import envelope_id
from zerg.storage_v2.contracts import hash_records

T0 = 1_790_000_000_000_000  # order_time_us of the first row


def _record(event_id: str, role: str, at_s: float, **fields) -> dict:
    return {
        "event_id": event_id,
        "order_time_us": T0 + int(at_s * 1_000_000),
        "event_subordinal": 0,
        "role": role,
        "content_text": fields.pop("content_text", None),
        "tool_name": fields.pop("tool_name", None),
        "tool_input_json": fields.pop("tool_input_json", None),
        "tool_output_text": fields.pop("tool_output_text", None),
        "tool_call_id": fields.pop("tool_call_id", None),
        "thread_id": None,
        "branch_kind": fields.pop("branch_kind", None),
        "raw_record_ordinal": 0,
        **fields,
    }


def _iso(at_s: float) -> str:
    return datetime.fromtimestamp((T0 + int(at_s * 1_000_000)) / 1_000_000, tz=UTC).isoformat()


class _Transcript:
    """One provider source file, shipped one envelope at a time."""

    def __init__(self, stack, monkeypatch, provider: str, *, source: str = "history.jsonl", session: _Transcript | None = None) -> None:
        self.stack = stack
        self.monkeypatch = monkeypatch
        self.provider = provider
        self.source = source
        # Another source file of an existing session (a worker shipped into its parent).
        self.session_id = session.session_id if session is not None else uuid4()
        self.epoch = uuid4()
        self.generation = session.generation if session is not None else str(uuid4())
        self.offset = 0
        self.wakes: list[dict] = []
        original = storage_router._publish_storage_ingest_wake

        def recording(**kwargs):
            if kwargs.get("session_id") == str(self.session_id):
                self.wakes.append(dict(kwargs.get("commit_fields") or {}))
            return original(**kwargs)

        monkeypatch.setattr(storage_router, "_publish_storage_ingest_wake", recording)

    async def ship(self, records: list[dict], facts: list[tuple[int, str, float, dict]] = ()) -> dict:
        """Commit these render records (one raw line each); facts name a record by index."""
        tenant_id = get_settings().archive_primary_tenant_id
        lines = [json.dumps({"n": self.offset + index}).encode() + b"\n" for index in range(max(1, len(records)))]
        positions = []
        cursor = self.offset
        for line in lines:
            positions.append(cursor)
            cursor += len(line)
        start, end = self.offset, cursor
        self.offset = end
        placed = [{**record, "source_position": positions[index]} for index, record in enumerate(records)]
        identity = EnvelopeIdentity(
            tenant_id=tenant_id,
            machine_id="cinder",
            provider=self.provider,
            opaque_source_id=self.source,
            source_epoch=self.epoch,
            range_kind="byte_offset",
            range_start=start,
            range_end=end,
            record_hashes=hash_records(tuple(lines)),
        )
        payload = {
            "protocol_version": 2,
            "tenant_id": tenant_id,
            "machine_id": "cinder",
            "session_id": str(self.session_id),
            "provider": self.provider,
            "opaque_source_id": self.source,
            "source_epoch": str(self.epoch),
            "predecessor_source_epoch": None,
            "epoch_opened_at": "2026-09-01T12:00:00+00:00",
            "range_kind": "byte_offset",
            "range_start": start,
            "range_end": end,
            "render": {
                "generation_id": self.generation,
                "parser_revision": "engine-parser-v9",
                "ordering_revision": "semantic-order-v2",
                "records": placed,
            },
            "media": [],
            "session": {
                "environment": "local",
                "project": "longhouse",
                "cwd": "/workspace/longhouse",
                "git_repo": "cipher982/longhouse",
                "git_branch": "main",
                "started_at": "2026-09-01T11:00:00+00:00",
                "last_activity_at": "2026-09-01T12:00:00+00:00",
                "ended_at": None,
                "origin_kind": None,
                "hidden_from_default_timeline": False,
                "launch_actor": None,
                "launch_surface": None,
            },
            "records": [
                {"source_position": positions[index], "data_b64": base64.b64encode(line).decode("ascii")}
                for index, line in enumerate(lines)
            ],
            "facts": [
                {"kind": kind, "at": _iso(at_s), "source_position": positions[index], "payload": fact_payload}
                for index, kind, at_s, fact_payload in facts
            ],
            "expected_envelope_id": envelope_id(identity),
        }
        response = await self.stack.client.post("/agents/storage/v2/envelopes", json=payload, headers={"X-Longhouse-Storage-Lane": "live"})
        assert response.status_code == 200, response.text
        return self.wakes[-1]

    async def read(self) -> dict:
        """The tail a browser reads: head branch, lite detail."""
        stored = await self.stack.catalog.call("storage.session.read.v2", {"session_id": str(self.session_id)})
        revision = int(stored["session"]["transcript_revision"])
        live = SimpleNamespace(
            provider=self.provider,
            origin_kind=None,
            device_id=None,
            started_at=None,
            runtime_display=SimpleNamespace(lifecycle="open"),
            capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
            session_state=SimpleNamespace(transcript=SimpleNamespace(transcript_revision=revision), run=None, delegation=None),
        )
        self.monkeypatch.setattr(storage_v2_workspace, "get_catalogd_client", lambda: self.stack.catalog)
        self.monkeypatch.setattr(storage_v2_workspace, "read_live_catalog_session", lambda *_a, **_k: (live, None, "1"))
        projection = await storage_v2_workspace.build_storage_v2_projection(
            session_id=self.session_id, owner_id=1, branch_mode="head", limit=200, anchor="tail"
        )
        assert projection is not None
        return lite_projection(projection)


def _rows(wake: dict) -> dict | None:
    encoded = wake_rows_store().get(wake.get("rows_token"))
    return json.loads(encoded) if encoded is not None else None


def _client_refusal(held: dict, rows: dict) -> str | None:
    """The web client's checks before it applies rows (useAgentSessions.wakeRowsRefusal)."""
    if held["generation_id"] != rows["generation_id"]:
        return "generation"
    if held["head_session_id"] != rows["head_session_id"] or len(held["path_session_ids"]) > 1:
        return "stitched"
    if held["transcript_revision"] != rows["base_revision"]:
        return "revision"
    if held["items"] and not held["items"][-1]["event"].get("cursor"):
        return "notice_tail"
    first_at = datetime.fromisoformat(rows["items"][0]["timestamp"]) if rows["items"] else None
    held_ids = set()
    for item in held["items"]:
        event = item["event"]
        held_ids.add(event["id"])
        if (event.get("item") or {}).get("kind") == "tool_start":
            return "tool_start"
        ended = (event.get("turn_end") or {}).get("ended_at")
        if ended and first_at and datetime.fromisoformat(ended) >= first_at:
            return "turn_end"
    if any(item["event"]["id"] in held_ids for item in rows["items"]):
        return "already_held"
    return None


def _applied(held: dict, rows: dict) -> list[dict]:
    """The held rows with the pushed ones applied (useAgentSessions.applyWakeRows)."""
    states = rows["tool_states"]
    items = []
    for item in held["items"]:
        event = item["event"]
        state = states.get(event.get("tool_call_id") or "") if event.get("tool_name") else None
        if state and event.get("tool_call_state") != state:
            item = {**item, "event": {**event, "tool_call_state": state}}
        items.append(item)
    return items + rows["items"]


async def _assert_push_equals_read(transcript: _Transcript, held: dict, wake: dict) -> dict:
    rows = _rows(wake)
    assert rows is not None, f"no rows: {wake.get('rows_skipped')}"
    assert _client_refusal(held, rows) is None
    after = await transcript.read()
    assert wake["transcript_revision"] == rows["transcript_revision"] == after["transcript_revision"]
    assert rows["base_revision"] == held["transcript_revision"]
    applied = _applied(held, rows)
    assert [item["event"]["id"] for item in applied] == [item["event"]["id"] for item in after["items"]]
    assert applied == after["items"]
    for item in rows["items"]:
        ref = item["event"].get("tool_presentation_ref")
        if ref:
            assert rows["tool_presentations"][ref] == after["tool_presentations"][ref]
    assert rows["generation_id"] == after["generation_id"]
    assert held["total"] + rows["events_added"] == after["total"]
    return after


@pytest.mark.asyncio
async def test_codex_rows_a_tool_result_finishing_a_held_call_and_a_turn_end_equal_a_read(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-wake-codex-") as stack:
        codex = _Transcript(stack, monkeypatch, "codex")
        encode = storage_router.encode_render_object
        monkeypatch.setattr(storage_router, "encode_render_object", lambda _: pytest.fail("wake re-encoded an ineligible or scalar batch"))
        first = await codex.ship(
            [
                _record("u1", "user", 0, content_text="list the files"),
                _record("a1", "assistant", 1, content_text="Looking."),
                _record("c1", "assistant", 2, tool_name="exec_command", tool_call_id="call-1", tool_input_json={"cmd": "ls"}),
            ]
        )
        # The first commit makes the transcript: there is nothing it could append to.
        assert first["rows_skipped"] == "new_transcript"
        assert type(first["transcript_revision"]) is int and first["catalog_commit_seq"] == first["transcript_revision"]
        held = await codex.read()
        assert held["items"][-1]["event"]["tool_call_state"] == "running"

        second = await codex.ship(
            [
                _record("r1", "tool", 3, tool_name="exec_command", tool_call_id="call-1", tool_output_text="a.py\nb.py\n"),
                _record("a2", "assistant", 4, content_text="Two files."),
            ],
            facts=[
                (1, "message.phase", 4, {"phase": "final_answer"}),
                (1, "turn.end", 4.5, {"duration_ms": 4500, "outcome": "completed"}),
            ],
        )
        after = await _assert_push_equals_read(codex, held, second)
        rows = _rows(second)
        assert rows["tool_states"] == {"call-1": "completed"}
        reply = after["items"][-1]["event"]
        assert reply["message_phase"] == "final_answer" and reply["turn_end"]["duration_ms"] == 4500

        monkeypatch.setattr(storage_router, "encode_render_object", encode)
        # A row written before the turn end's time takes the turn end over on a
        # read, so a client holding the end reads instead of appending.
        third = await codex.ship(
            [_record("c2", "assistant", 4.2, tool_name="exec_command", tool_call_id="call-2", tool_input_json={"cmd": "pwd"})]
        )
        assert _client_refusal(after, _rows(third)) == "turn_end"
        moved = await codex.read()
        assert [item["event"]["id"] for item in moved["items"] if item["event"].get("turn_end")] == ["c2"]


@pytest.mark.asyncio
async def test_a_compaction_and_a_failed_call_equal_a_read(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-wake-compact-") as stack:
        codex = _Transcript(stack, monkeypatch, "codex")
        await codex.ship(
            [
                _record("u1", "user", 0, content_text="go"),
                _record("c1", "assistant", 1, tool_name="exec_command", tool_call_id="call-1", tool_input_json={"cmd": "false"}),
            ]
        )
        held = await codex.read()
        wake = await codex.ship(
            [
                _record(
                    "r1", "tool", 2, tool_name="exec_command", tool_call_id="call-1", tool_output_text="exit 1", item={"outcome": "failed"}
                ),
                _record(
                    "k1",
                    "system",
                    3,
                    content_text="Context compacted",
                    interaction_kind="compaction_boundary",
                    item={"kind": "compaction", "compaction": {"key": "cmp-1", "part": "whole", "kind": "full"}},
                ),
            ],
            facts=[(1, "context.compaction", 3, {"trigger": "auto", "pre_tokens": 180_000})],
        )
        after = await _assert_push_equals_read(codex, held, wake)
        assert _rows(wake)["tool_states"] == {"call-1": "failed"}
        assert after["items"][-1]["event"]["compaction"]


@pytest.mark.asyncio
async def test_provisional_tool_starts_equal_a_read_and_the_client_reads_once_one_is_held(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-wake-starts-") as stack:
        omp = _Transcript(stack, monkeypatch, "omp")
        await omp.ship([_record("u1", "user", 0, content_text="go"), _record("a1", "assistant", 1, content_text="On it.")])
        held = await omp.read()
        started = await omp.ship(
            [
                _record(
                    "s1",
                    "assistant",
                    2,
                    tool_name="read",
                    tool_call_id="1_tool_a",
                    tool_input_json={"path": "a.py"},
                    item={"kind": "tool_start"},
                )
            ]
        )
        after = await _assert_push_equals_read(omp, held, started)
        assert after["items"][-1]["event"]["tool_call_state"] == "running"
        # The complete call replaces the provisional row on a read: a client
        # holding the start reads instead of appending.
        complete = await omp.ship(
            [_record("c1", "assistant", 3, tool_name="read", tool_call_id="1_tool_a", tool_input_json={"path": "a.py"})]
        )
        assert _client_refusal(after, _rows(complete)) == "tool_start"


@pytest.mark.asyncio
async def test_rows_a_read_needs_session_state_for_are_never_pushed(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-wake-skip-") as stack:
        claude = _Transcript(stack, monkeypatch, "claude")
        await claude.ship(
            [_record("u1", "user", 0, content_text="hi", parent_uuid="root"), _record("a1", "assistant", 1, content_text="hello")]
        )
        # A user row: its send receipt and, for Claude, a rewind sibling are session-wide.
        rewind = await claude.ship([_record("u2", "user", 2, content_text="hi again", parent_uuid="root")])
        assert rewind["rows_skipped"] == "user_row" and "rows_token" not in rewind
        # A row the adapter marked off the head branch.
        abandoned = await claude.ship([_record("a2", "assistant", 3, content_text="old", branch_kind="abandoned")])
        assert abandoned["rows_skipped"] == "abandoned_row"
        # A provider notification: its task facts and queued copies are session-wide.
        pi = _Transcript(stack, monkeypatch, "pi")
        await pi.ship([_record("pu", "user", 0, content_text="go")])
        notice = await pi.ship([_record("n1", "system", 4, content_text="Task finished", interaction_kind="provider_notification")])
        assert notice["rows_skipped"] == "notification"
        # A failure fact becomes a notice placed by time among held rows.
        failed = await claude.ship(
            [_record("a3", "assistant", 5, content_text="API Error")],
            facts=[(0, "step.api_error", 5, {"error": "overloaded", "status": 529})],
        )
        assert failed["rows_skipped"] == "fact:step.api_error"
        # A turn end with no row of this commit to land on would land on a held one.
        ended = await claude.ship([], facts=[(0, "turn.duration", 6, {"duration_ms": 6000})])
        assert ended["rows_skipped"] == "turn_end_anchor"
        # A commit that changes no row still moves the revision, with no rows.
        quiet = await claude.ship([], facts=[(0, "step.usage", 6.5, {"input_tokens": 10, "output_tokens": 2})])
        assert _rows(quiet)["items"] == [] and _rows(quiet)["base_revision"] == ended["transcript_revision"]
        # A pause alone is no reason: nothing a read adds can land in it.
        paused = await claude.ship([_record("a4", "assistant", 300, content_text="still here")])
        assert _rows(paused) is not None
        # A sleep of the machine inside a pause is a row a read places there.
        await stack.catalog.call(
            "machine.sleeps.record.v2",
            {"owner_id": 1, "device_id": "cinder", "sleeps": [{"slept_at": _iso(400), "woke_at": _iso(550)}], "received_at": _iso(560)},
        )
        later = await claude.ship([_record("a5", "assistant", 600, content_text="back")])
        assert later["rows_skipped"] == "machine_slept"
        # A row older than what is served lands among held rows.
        early = await claude.ship([_record("a6", "assistant", 7, content_text="late")])
        assert early["rows_skipped"] == "out_of_order"
        # Every wake still names its commit's revision, rows or not.
        revisions = [wake["transcript_revision"] for wake in claude.wakes]
        assert revisions == sorted(revisions) and len(set(revisions)) == len(revisions)


@pytest.mark.asyncio
async def test_the_previous_revision_is_the_one_the_rows_follow_across_commits(monkeypatch):
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-wake-chain-") as stack:
        codex = _Transcript(stack, monkeypatch, "codex")
        await codex.ship([_record("u1", "user", 0, content_text="go")])
        held = await codex.read()
        one = await codex.ship([_record("a1", "assistant", 1, content_text="one")])
        two = await codex.ship([_record("a2", "assistant", 2, content_text="two")])
        first, second = _rows(one), _rows(two)
        assert first["base_revision"] == held["transcript_revision"]
        assert second["base_revision"] == first["transcript_revision"]
        # Applied in order, the two pushes are the read after both.
        step = {**held, "items": _applied(held, first), "transcript_revision": first["transcript_revision"], "total": held["total"] + 1}
        await _assert_push_equals_read(codex, step, two)
        # Out of order, the later one does not follow what is held.
        assert _client_refusal(held, second) == "revision"


def test_a_wake_without_rows_skips_a_backfill_and_an_unappended_commit():
    from zerg.services.wake_rows import build_wake_rows

    def build(**overrides):
        kwargs = {
            "session_id": UUID(int=1),
            "owner_id": 1,
            "provider": "codex",
            "lane": "live",
            "commit": {"render_append": "new_generation", "transcript_revision": 9},
            "load_events": lambda: pytest.fail("ineligible wake decoded rows"),
            "records": [],
            "media_refs": [],
            **overrides,
        }
        return build_wake_rows(**kwargs)

    assert build(lane="repair") == (None, "backfill")
    assert build() == (None, "new_generation")
    assert build(
        commit={"render_append": {"generation_id": "g", "previous_transcript_revision": 8}, "transcript_revision": 9},
        media_refs=[{"media_hash": "x"}],
    ) == (
        None,
        "media",
    )


@pytest.mark.asyncio
async def test_a_second_source_is_read_not_pushed_and_its_rows_keep_their_own_ids(monkeypatch):
    """A worker file shipped into its parent session mints the same positional ids as the parent.

    Its rows are served under ids that name their source, so a client keyed by
    id shows both; a wake never pushes them (only a read folds copies), and the
    primary source's next rows still push and equal a read.
    """
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-wake-sources-") as stack:
        parent = _Transcript(stack, monkeypatch, "antigravity")
        await parent.ship([_record("antigravity-step-0-user", "user", 0, content_text="parent prompt")])
        await parent.ship([_record("antigravity-step-1-content", "assistant", 1, content_text="spawning a worker")])
        worker = _Transcript(stack, monkeypatch, "antigravity", source="worker.jsonl", session=parent)
        joined = await worker.ship(
            [
                _record("antigravity-step-0-user", "user", 2, content_text="worker task"),
                _record("antigravity-step-1-content", "assistant", 3, content_text="worker done"),
            ]
        )
        assert joined["rows_skipped"] == "secondary_source" and "rows_token" not in joined
        held = await parent.read()
        events = [item["event"] for item in held["items"]]
        assert [event["content_text"] for event in events] == ["parent prompt", "spawning a worker", "worker task", "worker done"]
        assert len({event["id"] for event in events}) == 4
        assert [event["id"] for event in events[:2]] == ["antigravity-step-0-user", "antigravity-step-1-content"]
        assert all(
            event["id"].startswith("src-") and event["id"].endswith(engine)
            for event, engine in zip(events[2:], ["step-0-user", "step-1-content"], strict=True)
        )
        more = await parent.ship([_record("antigravity-step-2-content", "assistant", 4, content_text="parent continues")])
        await _assert_push_equals_read(parent, held, more)


@pytest.mark.asyncio
async def test_a_commit_that_repeats_a_row_id_is_read_not_pushed(monkeypatch):
    """A read serves a record one source holds twice at one time once, and a
    second record under an engine id already used under an id naming its place
    (zerg.storage_v2.row_identity). Only a read decides that, so a commit that
    repeats an id pushes no rows; the commit after it pushes again."""
    async with _storage_v2_stack(monkeypatch, render_pool_factory=_InlineRenderPool, prefix="lh2-wake-repeats-") as stack:
        codex = _Transcript(stack, monkeypatch, "codex")
        await codex.ship([_record("u1", "user", 0, content_text="go")])
        copied = await codex.ship(
            [_record("a1", "assistant", 1, content_text="Working."), _record("a1", "assistant", 1, content_text="Working.")]
        )
        assert copied["rows_skipped"] == "repeated_row_id" and "rows_token" not in copied
        held = await codex.read()
        assert [item["event"]["id"] for item in held["items"]] == ["u1", "a1"]

        repeated = await codex.ship(
            [_record("a2", "assistant", 2, content_text="One."), _record("a2", "assistant", 3, content_text="Two.")]
        )
        assert repeated["rows_skipped"] == "repeated_row_id" and "rows_token" not in repeated
        held = await codex.read()
        ids = [item["event"]["id"] for item in held["items"]]
        assert ids[:3] == ["u1", "a1", "a2"] and ids[3].startswith("pos-") and ids[3].endswith(":a2")

        more = await codex.ship([_record("a3", "assistant", 4, content_text="Done.")])
        await _assert_push_equals_read(codex, held, more)
