"""Host render shadow: rebuild stored envelopes with the engine and compare.

Host-normalized transcripts, Phase 3 (control-plane
`docs/specs/host-normalized-transcripts.md`). The Runtime Host runs the
engine's normalizer (`longhouse-normalizer`, built into the image
at this commit) as one long-lived child process. A paced sweep takes sessions
with envelopes it has not compared yet, rebuilds each source epoch from stored
raw records plus the envelopes' capture witnesses, and records per envelope
whether the rebuild equals the render the laptop shipped. Nothing here changes
what is served: the laptop render stays current until Phase 4.
"""

from __future__ import annotations

import asyncio
import fcntl
import json
import logging
import os
import re
import tempfile
import time
from collections import Counter
from collections import defaultdict
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from dataclasses import asdict
from datetime import UTC
from datetime import datetime
from pathlib import Path
from typing import Any
from uuid import uuid4

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.constants import RETRIED_OUTCOMES
from zerg.catalogd.constants import REVISION_BOUND_OUTCOMES
from zerg.catalogd.constants import UNWITNESSED_OUTCOMES
from zerg.services.claude_channel_text import strip_claude_channel_wrapper
from zerg.services.derived_witness import DERIVED_WITNESS_PROVIDERS
from zerg.services.derived_witness import ProbeFailed
from zerg.services.derived_witness import ProbeKeys
from zerg.services.derived_witness import capture_with
from zerg.services.derived_witness import epoch_witnesses
from zerg.services.derived_witness import probe_keys
from zerg.services.derived_witness import probe_request
from zerg.services.derived_witness import probe_verdict
from zerg.services.derived_witness import single_native_source
from zerg.services.history_import_gate import DERIVED_MAX_YIELD_SECONDS
from zerg.services.history_import_gate import IMPORT_YIELD_RECHECK_SECONDS
from zerg.services.history_import_gate import HistoryImportGate
from zerg.services.raw_object_workers import RawObjectWorkerPool
from zerg.services.render_object_workers import RenderObjectWorkerPool

logger = logging.getLogger(__name__)

CAPTURE_WITNESS = "capture.witness"
DEFAULT_BINARY = "/usr/local/bin/longhouse-normalizer"
# The longest answer line: one envelope's render. The shipper cuts envelopes
# at a few MiB of raw, so this is a guard against a runaway line, not a size
# any real envelope approaches.
MAX_LINE_BYTES = 512 * 1024 * 1024
# The longest wait for the normalizer's next line: one envelope's rebuild.
REQUEST_TIMEOUT_SECONDS = 300.0
# An epoch has no size limit. Its bytes travel in a spool file on the data
# volume, read by the normalizer range by range, and its answer streams one
# envelope at a time, so memory on both sides is one envelope's parse and
# render; disk holds one copy of the epoch's raw while it rebuilds.
SPOOL_DIRNAME = "normalizer-spool"
# Background reads wait behind user and live work instead of failing fast.
READ_QUEUE_SECONDS = 30.0
SWEEP_IDLE_SECONDS = 60.0
RECORD_CHUNK = 1_000
SWEEP_PACE_SECONDS = 2.0
# A session whose catalog calls failed waits this long before the sweep takes
# it up again, so one bad session cannot hold the head of the queue.
SESSION_BACKOFF_SECONDS = 30 * 60.0
SWEEP_BATCH = 4
# How long after start the sweep waits before its first candidates call.
_DEFAULT_BOOT_QUIET_SECONDS = 120.0
# The sweep is derived work: it runs only while source and control writes
# (ingest, heartbeats, presence, input receipts) have room in the catalog
# writer queue. A primary queue deeper than this many writes means the writer
# is busy with something that matters more, so the sweep waits.
WRITER_HEADROOM_MAX_PRIMARY_DEPTH = 8
HEADROOM_WAIT_SECONDS = 5.0
HEADROOM_MAX_WAIT_SECONDS = 120.0


async def wait_for_writer_headroom(catalog: CatalogClient, *, max_wait_seconds: float = HEADROOM_MAX_WAIT_SECONDS) -> bool:
    """Wait, bounded, until the catalog writer's primary queue is nearly empty.

    Returns False when it stayed busy for the whole bound, so the caller skips
    its derived work this time instead of adding load to a saturated writer.
    """
    deadline = time.monotonic() + max_wait_seconds
    delay = 1.0
    while True:
        try:
            admission = (await catalog.call("ping.v2", {})).get("writer_admission") or {}
            primary = int(admission.get("depth", 0)) - int(admission.get("derived_depth", 0))
            if primary <= WRITER_HEADROOM_MAX_PRIMARY_DEPTH:
                return True
        except CatalogRemoteError:
            pass
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        await asyncio.sleep(min(delay, remaining))
        delay = min(delay * 2, HEADROOM_WAIT_SECONDS)


RENDER_FIELDS = (
    "item",
    "event_id",
    "parent_uuid",
    "order_time_us",
    "source_position",
    "event_subordinal",
    "role",
    "content_text",
    "tool_name",
    "tool_input_json",
    "tool_output_text",
    "tool_call_id",
    "thread_id",
    "branch_kind",
    "interaction_kind",
    "raw_record_ordinal",
)


class NormalizerUnavailable(RuntimeError):
    """The engine binary is not installed in this image."""


def normalizer_binary() -> str | None:
    configured = os.getenv("LONGHOUSE_NORMALIZER_BIN", "").strip()
    if configured:
        return configured if os.access(configured, os.X_OK) else None
    # Only the engine built into this image at this commit; a laptop engine on
    # PATH is another revision and would compare the wrong normalizer.
    return DEFAULT_BINARY if os.access(DEFAULT_BINARY, os.X_OK) else None


class NormalizerWorker:
    """One `longhouse-normalizer` child; one request at a time."""

    def __init__(self, binary: str | None = None, *, timeout_seconds: float = REQUEST_TIMEOUT_SECONDS) -> None:
        self.binary = binary or normalizer_binary()
        self.timeout_seconds = timeout_seconds
        self._process: asyncio.subprocess.Process | None = None
        self._lock = asyncio.Lock()
        self.peak_rss_kib = 0
        # The engine's parser revision, learned from its first answer.
        self.revision: str | None = None

    async def _ensure(self) -> asyncio.subprocess.Process:
        if self.binary is None:
            raise NormalizerUnavailable("longhouse-normalizer is not installed; set LONGHOUSE_NORMALIZER_BIN")
        if self._process is None or self._process.returncode is not None:
            self._process = await asyncio.create_subprocess_exec(
                self.binary,
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL,
                limit=MAX_LINE_BYTES,
            )
        return self._process

    def _sample_rss(self) -> None:
        if self._process is None:
            return
        try:
            with open(f"/proc/{self._process.pid}/status", encoding="ascii") as status:
                for line in status:
                    if line.startswith("VmHWM:"):
                        self.peak_rss_kib = max(self.peak_rss_kib, int(line.split()[1]))
        except OSError:
            return

    async def _readline(self, process: asyncio.subprocess.Process) -> bytes:
        assert process.stdout is not None
        try:
            line = await asyncio.wait_for(process.stdout.readline(), self.timeout_seconds)
        except (TimeoutError, ConnectionResetError, asyncio.LimitOverrunError, ValueError):
            await self._kill()
            raise
        self._sample_rss()
        if not line:
            await self._kill()
            raise RuntimeError("normalizer exited without answering")
        return line

    @asynccontextmanager
    async def stream(self, request: dict[str, Any]) -> AsyncIterator["NormalizerAnswers"]:
        """Send one request and read its answer envelope by envelope.

        The worker is held until the closing line is read: a caller that
        stops early has the rest drained, and one that fails or is cancelled
        mid-answer drops the process, so no answer reaches the next caller.
        """
        line_out = await asyncio.to_thread(lambda: json.dumps(request, separators=(",", ":")).encode() + b"\n")
        async with self._lock:
            process = await self._ensure()
            assert process.stdin is not None
            answers = NormalizerAnswers(self, process)
            finished = False
            try:
                process.stdin.write(line_out)
                await process.stdin.drain()
                await answers.open()
                yield answers
                async for _unread in answers:
                    pass
                finished = True
            except (BrokenPipeError, ConnectionResetError):
                await self._kill()
                raise
            finally:
                if not finished:
                    process, self._process = self._process, None
                    if process is not None and process.returncode is None:
                        process.kill()

    async def rebuild(self, request: dict[str, Any]) -> dict[str, Any]:
        """The whole answer at once, for requests of one envelope or none."""
        async with self.stream(request) as answers:
            envelopes = [answer async for answer in answers]
        return {**(answers.trailer or {}), "envelopes": envelopes}

    async def probe(self) -> str | None:
        """Learn the engine's revision before there is anything to rebuild.

        Every answer names the revision, an error answer included, so an empty
        request is enough. Without this, stored matches from an older revision
        would wait for a new witnessed envelope before being rechecked.
        """
        await self.rebuild({})
        return self.revision

    async def _kill(self) -> None:
        process, self._process = self._process, None
        if process is not None and process.returncode is None:
            process.kill()
            await process.wait()

    async def close(self) -> None:
        async with self._lock:
            process, self._process = self._process, None
            if process is not None and process.returncode is None:
                assert process.stdin is not None
                process.stdin.close()
                try:
                    await asyncio.wait_for(process.wait(), 5)
                except TimeoutError:
                    process.kill()
                    await process.wait()


class NormalizerAnswers:
    """One request's answer: the opening line, each envelope's, then the closing line."""

    def __init__(self, worker: NormalizerWorker, process: asyncio.subprocess.Process) -> None:
        self._worker = worker
        self._process = process
        self.head: dict[str, Any] = {}
        self.trailer: dict[str, Any] | None = None
        self.count = 0

    @property
    def generation(self) -> dict[str, Any] | None:
        generation = (self.trailer or self.head).get("generation")
        return generation if isinstance(generation, dict) else None

    @property
    def error(self) -> str | None:
        return None if self.trailer is None or "error" not in self.trailer else str(self.trailer["error"])

    def _learn(self, line: dict[str, Any]) -> None:
        if line.get("revision"):
            self._worker.revision = str(line["revision"])

    async def open(self) -> None:
        """Read the opening line, or the closing line of a request it could not read."""
        line = json.loads(await self._worker._readline(self._process))
        self._learn(line)
        if line.get("done"):
            self.trailer = line
        else:
            self.head = line

    def __aiter__(self) -> "NormalizerAnswers":
        return self

    async def __anext__(self) -> dict[str, Any]:
        if self.trailer is not None:
            raise StopAsyncIteration
        raw = await self._worker._readline(self._process)
        line = await asyncio.to_thread(json.loads, raw) if len(raw) > 1 << 20 else json.loads(raw)
        if line.get("done"):
            self._learn(line)
            self.trailer = line
            raise StopAsyncIteration
        self.count += 1
        return line["envelope"]


def spool_dir() -> Path:
    """Where normalizer requests' bytes are written: the data volume, not a RAM /tmp."""
    from zerg.config import get_settings

    directory = get_settings().data_dir / SPOOL_DIRNAME
    directory.mkdir(parents=True, exist_ok=True)
    return directory


def remove_stale_spools(directory: Path | None = None) -> int:
    """Remove the spools of requests whose process is gone.

    A spool's owner holds an exclusive flock on it until the request is
    answered, and the kernel drops that lock when the owner dies, however it
    dies. A spool no process holds is an orphan, whatever its age; one held by
    any live process (the server, or a `db host-rebuild` beside it) is skipped.
    """
    directory = directory or spool_dir()
    removed = 0
    for path in directory.glob("epoch-*"):
        try:
            fd = os.open(path, os.O_RDONLY)
        except OSError:
            continue
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            os.close(fd)
            continue
        try:
            path.unlink(missing_ok=True)
            removed += 1
        finally:
            os.close(fd)
    return removed


class EpochSpool:
    """The file one normalizer request's bytes travel in.

    Records go first, end to end in request order (the normalizer finds each
    by adding up lengths), then each media blob once at the offset it is
    named by. The file is removed when the request is answered; until then
    its open handle holds the flock that marks it live, and opening a spool
    removes every spool whose owner died.
    """

    def __init__(self, directory: Path | None = None) -> None:
        directory = directory or spool_dir()
        while True:
            fd, name = tempfile.mkstemp(prefix="epoch-", dir=directory)
            fcntl.flock(fd, fcntl.LOCK_EX)
            # Another process's cleanup can lock and remove the file between
            # its creation and our lock; then it is no longer ours to fill.
            if os.fstat(fd).st_nlink:
                break
            os.close(fd)
        self.path = Path(name)
        self._file = os.fdopen(fd, "wb")
        self.size = 0
        self.media: dict[str, dict[str, int]] = {}
        try:
            remove_stale_spools(directory)
        except OSError:
            logger.warning("Could not clean the normalizer spool directory", exc_info=True)

    def add_records(self, records: Any) -> list[dict[str, int]]:
        assert not self.media, "records go before media"
        wire = []
        for record in records:
            self._file.write(record.data)
            wire.append({"source_position": record.source_position, "length": len(record.data)})
            self.size += len(record.data)
        return wire

    def add_media(self, sha256: str, data: bytes) -> None:
        if sha256 in self.media:
            return
        self.media[sha256] = {"offset": self.size, "length": len(data)}
        self._file.write(data)
        self.size += len(data)

    def seal(self) -> None:
        """Flush before the normalizer reads it; the handle stays open to hold the lock."""
        self._file.flush()

    def remove(self) -> None:
        self.path.unlink(missing_ok=True)
        self._file.close()


@asynccontextmanager
async def epoch_spool() -> AsyncIterator[EpochSpool]:
    spool = await asyncio.to_thread(EpochSpool)
    try:
        yield spool
    finally:
        await asyncio.to_thread(spool.remove)


def _as_ingested_facts(facts: object, row: dict[str, Any]) -> list[dict[str, Any]]:
    """Host facts as ingest would store them: the wire parser's checks and cap,
    then one row per (position, kind), the first one winning."""
    from zerg.storage_v2.envelope_wire import _parse_provider_facts

    stored: dict[tuple[int, str], dict[str, Any]] = {}
    for fact in _parse_provider_facts(facts, range_start=row["range_start"], range_end=row["range_end"]):
        stored.setdefault((fact["source_position"], fact["kind"]), fact)
    return list(stored.values())


def _render_row(record: dict[str, Any]) -> dict[str, Any]:
    return {field: record.get(field) for field in RENDER_FIELDS}


def _sort_key(row: dict[str, Any]) -> tuple:
    return (row["order_time_us"], row["source_position"], row["event_subordinal"], row["event_id"])


def _at(value: str) -> datetime:
    return datetime.fromisoformat(value.replace("Z", "+00:00"))


def _first_difference(laptop: list[dict[str, Any]], host: list[dict[str, Any]]) -> str | None:
    if len(laptop) != len(host):
        laptop_ids = [row["event_id"] for row in laptop]
        host_ids = [row["event_id"] for row in host]
        return f"rows laptop={len(laptop)} host={len(host)}; only laptop={sorted(set(laptop_ids) - set(host_ids))[:3]} only host={sorted(set(host_ids) - set(laptop_ids))[:3]}"
    for index, (left, right) in enumerate(zip(laptop, host, strict=True)):
        for field in RENDER_FIELDS:
            if left.get(field) != right.get(field):
                return f"row {index} ({left.get('event_id')}) {field}: laptop={json.dumps(left.get(field))[:300]} host={json.dumps(right.get(field))[:300]}"
    return None


def lossy_difference(laptop: list[dict[str, Any]], host: list[dict[str, Any]]) -> bool:
    """Whether the host render loses or changes what the served render shows.

    A new normalizer revision may add rows (a turn end, withheld reasoning) and
    item facts; those are what a rebuild is for. Dropping a served row, or
    changing any other field of one, is a loss."""

    by_id = {row["event_id"]: row for row in host}
    for left in laptop:
        right = by_id.get(left["event_id"])
        if right is None:
            return True
        if any(_comparable(left, field) != _comparable(right, field) for field in RENDER_FIELDS if field != "item"):
            return True
    return False


def lost_content(served: list[dict[str, Any]], host: list[dict[str, Any]]) -> list[tuple]:
    """What the served render shows that the host render does not show anywhere.

    Content is each row's text, each tool call (name and input) and each tool
    output, counted. Ids, order, roles and item facts may change with a parser
    fix (an old engine minted random ids, rendered OMP tool calls as system
    rows); a piece of content that disappears is a loss, except where the same
    row's text was the old parser's mistake (`_corrected_text`).
    """
    host_by_id = {row["event_id"]: row for row in host}

    def units(rows: list[dict[str, Any]], *, corrections: bool) -> Counter:
        counted: Counter = Counter()
        for row in rows:
            text = _comparable(row, "content_text")
            if text and not (corrections and _corrected_text(text, host_by_id.get(row["event_id"]))):
                counted[("text", text)] += 1
            if row.get("tool_name") or row.get("tool_input_json") is not None:
                counted[("tool_call", row.get("tool_name"), json.dumps(row.get("tool_input_json"), sort_keys=True))] += 1
            if row.get("tool_output_text"):
                counted[("tool_output", row["tool_output_text"])] += 1
        return counted

    return list((units(served, corrections=True) - units(host, corrections=False)).elements())


_COMPACTED = re.compile(r"Conversation compacted \[trigger=(\w+) pre_tokens=(\d+)\]")
_TASK_SUMMARY = re.compile(r"<summary>([\s\S]*?)</summary>")
_TASK_BLOCK = re.compile(r"<task-notification>[\s\S]*?</task-notification>")
_CLAUDE_NOTIFICATION_PREAMBLE = "[SYSTEM NOTIFICATION - NOT USER INPUT]"


def _corrected_text(served: str, host: dict[str, Any] | None) -> bool:
    """Whether a newer parser rewrote this row's text because the old one was wrong.

    Each case was found by comparing old renders with host renders on dogfood
    history, and each keeps what the old text meant on the same row:
    - Longhouse's own delivery markup around a message sent from the app is
      stripped (`strip_claude_channel_wrapper`); the message stays.
    - Claude Code's raw `<task-notification>` XML, once shown as a user
      message, is its `<summary>`.
    - A Claude compaction marker's trigger and token count move from its text
      into its compaction item facts.
    - Claude Code's "[SYSTEM NOTIFICATION - NOT USER INPUT]" preamble, once
      shown in place of the notification after it, is the notification.
    """
    if host is None:
        return False
    text = host.get("content_text") or ""
    if not text:
        return False
    if strip_claude_channel_wrapper(served) == text != served:
        return True
    if "<task-notification>" in served:
        # Nothing but notices (and Claude Code's preamble before them).
        residue = _TASK_BLOCK.sub("", served).strip()
        summaries = [summary.strip() for summary in _TASK_SUMMARY.findall(served)]
        return (
            (not residue or residue.startswith(_CLAUDE_NOTIFICATION_PREAMBLE))
            and bool(summaries)
            and all(summary in text for summary in summaries)
        )
    compacted = _COMPACTED.fullmatch(served)
    if compacted is not None:
        facts = (host.get("item") or {}).get("compaction") or {}
        return (
            text == "Conversation compacted"
            and facts.get("trigger") == compacted.group(1)
            and str(facts.get("pre_tokens")) == compacted.group(2)
        )
    return served.startswith(_CLAUDE_NOTIFICATION_PREAMBLE) and "<task-notification>" not in served


# Parser revisions before engine-parser-v5 wrote reasoning text behind this
# literal; v5 carries the kind in `item` instead. Dropping it changes no thought.
_LEGACY_REASONING_PREFIX = "Thinking:\n"


def _comparable(row: dict[str, Any], field: str) -> Any:
    value = row.get(field)
    if field == "content_text" and isinstance(value, str) and value.startswith(_LEGACY_REASONING_PREFIX):
        return value[len(_LEGACY_REASONING_PREFIX) :]
    return value


async def _ingested_rows(
    *,
    catalog: CatalogClient,
    raw_workers: RawObjectWorkerPool,
    session_id: str,
    owner_id: object,
    raw_spec: Any,
    envelope_id: str,
    records: list[dict[str, Any]],
    revision: str,
    manifest_cache: dict[str, dict[str, dict[str, object]]],
) -> list[dict[str, Any]]:
    """The host render as ingest would store it.

    The stored laptop render passed through the wire parser and the ingest
    classifier, which still correct `interaction_kind` and some Claude text.
    Run the host rebuild through the same two steps so the comparison asks
    only whether the engines agree. Both steps go away when the host render
    becomes authoritative.
    """
    spec = await host_render_spec(
        catalog=catalog,
        raw_workers=raw_workers,
        session_id=session_id,
        owner_id=owner_id,
        raw_spec=raw_spec,
        envelope_id=envelope_id,
        records=records,
        generation={"generation_id": str(uuid4()), "parser_revision": revision or "unknown", "ordering_revision": "host-shadow"},
        manifest_cache=manifest_cache,
    )
    return sorted((_render_row(asdict(record)) for record in spec.records), key=_sort_key)


async def host_render_spec(
    *,
    catalog: CatalogClient,
    raw_workers: RawObjectWorkerPool,
    session_id: str,
    owner_id: object,
    raw_spec: Any,
    envelope_id: str,
    records: list[dict[str, Any]],
    generation: dict[str, Any],
    manifest_cache: dict[str, dict[str, dict[str, object]]],
    lane: str = "repair",
    projector_read: bool = True,
) -> Any:
    """A host-built render as ingest would seal it: the wire parser, then the ingest classifier."""
    from zerg.services.storage_v2_semantics import enrich_render_interaction_kinds
    from zerg.storage_v2.envelope_wire import parse_render_spec

    spec = parse_render_spec(
        {
            "generation_id": str(generation["generation_id"]),
            "parser_revision": str(generation["parser_revision"]),
            "ordering_revision": str(generation["ordering_revision"]),
            "records": records,
        },
        raw_spec=raw_spec,
        source_envelope_id=envelope_id,
    )
    assert spec is not None
    return await enrich_render_interaction_kinds(
        catalog=catalog,
        raw_workers=raw_workers,
        session_id=session_id,
        owner_id=str(owner_id) if owner_id is not None else None,
        raw_spec=raw_spec,
        render_spec=spec,
        manifest_cache=manifest_cache,
        lane=lane,
        projector_read=projector_read,
    )


async def shadow_session(
    *,
    catalog: CatalogClient,
    raw_workers: RawObjectWorkerPool,
    render_workers: RenderObjectWorkerPool,
    worker: NormalizerWorker,
    session_id: str,
) -> list[dict[str, Any]]:
    """Compare every unanswered envelope of one session; return result rows.

    Every envelope it takes up gets exactly one row. A fault that is not the
    normalizer's answer (a busy or missing object, an unreadable blob, a
    catalog timeout) is an `error`, retried after the session cooldown; only a
    completed comparison is a `match` or `mismatch`.
    """
    inputs = await read_rebuild_inputs(catalog, session_id)
    if inputs.get("found") is not True:
        return []
    checked: dict[str, dict[str, Any]] = inputs["checked"]

    def unanswered(row: dict[str, Any]) -> bool:
        previous = checked.get(row["envelope_id"])
        if previous is None or previous["outcome"] in RETRIED_OUTCOMES:
            return True
        stale = worker.revision is not None and previous["revision"] != worker.revision
        if previous["outcome"] in UNWITNESSED_OUTCOMES and row["provider"] in DERIVED_WITNESS_PROVIDERS:
            # Recorded before the host derived witnesses, or refused by an older normalizer.
            return not previous["explained"] or stale
        return previous["outcome"] in REVISION_BOUND_OUTCOMES and stale

    results: list[dict[str, Any]] = []

    def result(row: dict[str, Any], outcome: str, detail: str | None = None, elapsed_us: int | None = None) -> None:
        results.append(
            {
                "envelope_id": row["envelope_id"],
                "session_id": session_id,
                "provider": row["provider"],
                "source_epoch": row["source_epoch"],
                "range_start": row["range_start"],
                "outcome": outcome,
                "detail": detail[:2_000] if detail is not None else None,
                "normalizer_revision": worker.revision or "unknown",
                "elapsed_us": elapsed_us,
            }
        )

    capture: dict[tuple[str, int], dict[str, Any]] = {}
    provider_facts: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for fact in inputs["facts"]:
        if fact["kind"] == CAPTURE_WITNESS:
            capture[(fact["source_epoch"], fact["source_position"])] = fact
        elif not str(fact["kind"]).startswith("capture."):
            provider_facts[fact["source_epoch"]].append(fact)
    render_by_envelope = {row["source_envelope_id"]: row for row in inputs["render_objects"]}
    media_by_envelope: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for row in inputs["media"]:
        media_by_envelope[row["envelope_id"]].append(row)
    epochs: dict[tuple[str, str, str, str], list[dict[str, Any]]] = defaultdict(list)
    for row in inputs["raw_objects"]:
        epochs[(row["machine_id"], row["provider"], row["opaque_source_id"], row["source_epoch"])].append(row)
    # One manifest snapshot per session for the ingest classifier's prior-raw context.
    manifest_cache: dict[str, dict[str, dict[str, object]]] = {}

    def classified(row: dict[str, Any]) -> str:
        return "raw_only" if row["envelope_id"] not in render_by_envelope else "no_witness"

    single_source = single_native_source(inputs)
    for (_machine, provider, _source, epoch), rows in epochs.items():
        rows.sort(key=lambda row: row["range_start"])
        pending = [row for row in rows if unanswered(row)]
        if not pending:
            continue
        witnessed = {row["range_start"] for row in rows if (epoch, row["range_start"]) in capture}
        # Shipped by an engine from before capture witnesses: the host derives
        # a witness where the stored evidence fixes every field the render reads.
        derived = await epoch_witnesses(
            raw_workers=raw_workers,
            render_workers=render_workers,
            inputs=inputs,
            served_objects=render_by_envelope,
            session_id=session_id,
            provider=provider,
            epoch=epoch,
            rows=rows,
            witnessed=witnessed,
            single_source=single_source,
            read_queue_seconds=READ_QUEUE_SECONDS,
        )
        refused: dict[int, str | None] = dict(derived.refused)
        if not witnessed and not derived.payloads:
            # A refusal names why, so the sweep never derives for it again at this revision.
            for row in pending:
                result(row, classified(row), refused.get(row["range_start"]))
            continue
        # The pending rows still owed a result, by range start.
        owed = {row["range_start"]: row for row in pending}
        timed: list[dict[str, Any]] = []

        def settle(
            start: int,
            outcome: str,
            detail: str | None = None,
            *,
            normalized: bool = False,
            owed: dict[int, dict[str, Any]] = owed,
            timed: list[dict[str, Any]] = timed,
        ) -> None:
            row = owed.pop(start, None)
            if row is not None:
                result(row, outcome, detail)
                if normalized:
                    timed.append(results[-1])

        phase = "reading stored inputs"
        started = time.monotonic()
        try:
            async with epoch_request(
                raw_workers=raw_workers,
                inputs=inputs,
                session_id=session_id,
                provider=provider,
                epoch=epoch,
                rows=rows,
                capture=capture_with(capture, derived, epoch=epoch, at=inputs["epoch_opened_at"].get(epoch, "")),
                media_by_envelope=media_by_envelope,
            ) as request:
                phase = "normalizer"
                probes = ProbeKeys()
                if derived.payloads:
                    # The same epoch with every value the host cannot derive changed,
                    # first, so each envelope's verdict is known as its render arrives.
                    try:
                        probes = await probe_keys(worker, probe_request(request, derived), derived)
                    except NormalizerUnavailable:
                        raise
                    except Exception as exc:  # noqa: BLE001 - retried after the cooldown
                        for start in [start for start in owed if start in derived.payloads and not refused.get(start)]:
                            settle(start, "error", f"normalizer probe: {type(exc).__name__}: {exc}")
                async with worker.stream(request) as answers:
                    async for answer in answers:
                        start = int(answer.get("range_start", -1))
                        row = owed.get(start)
                        if row is None:
                            continue
                        if start not in witnessed:
                            if start not in derived.payloads or refused.get(start):
                                settle(start, classified(row), refused.get(start))
                                continue
                            try:
                                verdict = probe_verdict(answer, probes, start, derived.reset_rows.get(start))
                            except ProbeFailed as exc:
                                settle(start, "error", f"normalizer probe: {exc}")
                                continue
                            if verdict is not None:
                                settle(start, classified(row), verdict)
                                continue
                        if answer.get("error"):
                            settle(start, "error", str(answer["error"]), normalized=True)
                            continue
                        laptop_object = render_by_envelope.get(row["envelope_id"])
                        host_revisions = comparable_revisions(worker.revision)
                        if laptop_object is not None and host_revisions and laptop_object.get("parser_revision") not in host_revisions:
                            settle(
                                start,
                                "revision_skew",
                                f"laptop {laptop_object.get('parser_revision')} host {worker.revision}",
                                normalized=True,
                            )
                            continue
                        phase = "comparing"
                        try:
                            outcome, detail = await _compare(
                                catalog=catalog,
                                raw_workers=raw_workers,
                                render_workers=render_workers,
                                session_id=session_id,
                                owner_id=inputs.get("owner_id"),
                                row=row,
                                raw_spec=await read_raw(raw_workers, row),
                                rebuilt=answer["render"],
                                laptop_object=laptop_object,
                                stored_facts=[
                                    fact
                                    for fact in provider_facts.get(epoch, [])
                                    if row["range_start"] <= fact["source_position"] < row["range_end"]
                                ],
                                manifest_cache=manifest_cache,
                                revision=worker.revision or "",
                            )
                        except Exception as exc:  # noqa: BLE001 - retried after the cooldown
                            settle(start, "error", f"comparing: {type(exc).__name__}: {exc}", normalized=True)
                            continue
                        finally:
                            phase = "normalizer"
                        settle(start, outcome, detail, normalized=True)
                if answers.error is not None:
                    for start in list(owed):
                        settle(start, "error", answers.error)
                for start in list(owed):
                    settle(start, "error", f"normalizer answered {answers.count} envelopes for {len(rows)}")
        except NormalizerUnavailable:
            raise
        except _MediaMissing as exc:
            for start in list(owed):
                settle(start, "media_missing", str(exc))
        except Exception as exc:  # noqa: BLE001 - retried after the cooldown
            for start in list(owed):
                settle(start, "error", f"{phase}: {type(exc).__name__}: {exc}")
        per_envelope_us = int((time.monotonic() - started) * 1_000_000 / max(1, len(rows)))
        for row in timed:
            row["elapsed_us"] = per_envelope_us
    return results


# Rows asked for per rebuild-inputs page; catalogd also cuts a page by bytes.
REBUILD_PAGE_ROWS = 1_000


async def read_rebuild_inputs(catalog: CatalogClient, session_id: str) -> dict[str, Any]:
    """Everything a rebuild of one session reads, assembled from pages.

    One catalogd frame holds 8 MiB, which a long session's inputs outgrow, so
    each list is read page by page in a stable key order. The answer has the
    shape the sweep and the host rebuild read: raw_objects, facts,
    render_objects, host_rendered, media and checked, plus the scalar head.
    """
    head = await catalog.call("storage.session.rebuild_inputs.v2", {"session_id": session_id})
    if head.get("found") is not True:
        return head
    lists: dict[str, list[dict[str, Any]]] = {}
    for section in head["sections"]:
        rows: list[dict[str, Any]] = []
        after: Any = None
        while True:
            page = await catalog.call(
                "storage.session.rebuild_inputs.page.v2",
                {"session_id": session_id, "section": section, "after": after, "limit": REBUILD_PAGE_ROWS},
            )
            rows.extend(page["rows"])
            after = page.get("next")
            if after is None:
                break
        lists[section] = rows
    return {
        **{key: value for key, value in head.items() if key != "sections"},
        "raw_objects": lists["raw_objects"],
        "facts": [{key: value for key, value in row.items() if key != "id"} for row in lists["facts"]],
        "render_objects": [{key: value for key, value in row.items() if key != "host_generations"} for row in lists["render_objects"]],
        "host_rendered": [
            [row["source_envelope_id"], generation] for row in lists["render_objects"] for generation in row["host_generations"]
        ],
        "media": [{key: value for key, value in row.items() if key != "id"} for row in lists["media"]],
        "checked": {
            row["envelope_id"]: {"outcome": row["outcome"], "revision": row["revision"], "explained": row.get("explained", True)}
            for row in lists["checked"]
        },
    }


class _MediaMissing(Exception):
    """A media blob the envelope references was deleted: the epoch can never be rebuilt."""


def comparable_revisions(revision: str | None) -> frozenset[str]:
    """The laptop generation revisions the host's normalizer revision covers.

    The worker reports `<file parser>+<cursor store parser>`. A laptop render
    generation names the one parser that made it, and which one depends on the
    source (a Cursor JSONL transcript goes through the file parser), so a
    laptop render is comparable when its revision is either part.
    """
    return frozenset(part for part in (revision or "").split("+") if part)


async def read_raw(raw_workers: RawObjectWorkerPool, row: dict[str, Any]) -> Any:
    """One stored envelope's raw records."""
    decoded = await raw_workers.read(
        row["object_path"],
        row["object_hash"],
        row["tenant_id"],
        lane="repair",
        queue_timeout_seconds=READ_QUEUE_SECONDS,
        operation_timeout_seconds=30.0,
    )
    return decoded.spec


@asynccontextmanager
async def epoch_request(
    *,
    raw_workers: RawObjectWorkerPool,
    inputs: dict[str, Any],
    session_id: str,
    provider: str,
    epoch: str,
    rows: list[dict[str, Any]],
    capture: dict[tuple[str, int], dict[str, Any]],
    media_by_envelope: dict[str, list[dict[str, Any]]],
) -> AsyncIterator[dict[str, Any]]:
    """The normalizer request for one stored epoch, its bytes in a spool file.

    Raw objects are read one at a time and written straight to the spool, so
    the server holds one envelope's records, whatever the epoch weighs. The
    spool is removed when the caller is done with the request.
    """
    async with epoch_spool() as spool:
        envelopes = []
        wanted_media: dict[str, dict[str, Any]] = {}
        for row in rows:
            records = (await read_raw(raw_workers, row)).records
            wire = await asyncio.to_thread(spool.add_records, records)
            del records
            facts = []
            witness = capture.get((epoch, row["range_start"]))
            if witness is not None:
                facts.append({key: witness[key] for key in ("kind", "at", "source_position", "payload")})
            refs = []
            for media in media_by_envelope.get(row["envelope_id"], []):
                refs.append(
                    {
                        "sha256": media["media_hash"],
                        "source_position": row["range_start"],
                        "ref_key": media.get("ref_key") or "",
                        "availability": "available",
                    }
                )
                if not media.get("object_path"):
                    if media.get("state") == "deleted":
                        raise _MediaMissing(f"media {media['media_hash']} was deleted")
                    raise LookupError(f"media {media['media_hash']} has no stored object ({media.get('state')})")
                wanted_media.setdefault(media["media_hash"], media)
            envelopes.append(
                {
                    "range_start": row["range_start"],
                    "range_end": row["range_end"],
                    "records": wire,
                    "facts": facts,
                    "media": refs,
                }
            )
        for media_hash, media in wanted_media.items():
            # A blob the host cannot read is an error, never a silent difference.
            blob = await raw_workers.read_media(
                media["object_path"],
                media_hash,
                lane="repair",
                queue_timeout_seconds=READ_QUEUE_SECONDS,
                operation_timeout_seconds=30.0,
            )
            await asyncio.to_thread(spool.add_media, media_hash, blob.data)
        spool.seal()
        yield {
            "id": epoch,
            "provider": provider,
            "session_id": session_id,
            "source_epoch": epoch,
            "epoch_opened_at": inputs["epoch_opened_at"].get(epoch, ""),
            "range_kind": rows[0]["range_kind"],
            "spool": str(spool.path),
            "envelopes": envelopes,
            "media": spool.media,
        }


async def _compare(
    *,
    catalog: CatalogClient,
    raw_workers: RawObjectWorkerPool,
    render_workers: RenderObjectWorkerPool,
    session_id: str,
    owner_id: object,
    row: dict[str, Any],
    raw_spec: Any,
    rebuilt: dict[str, Any],
    laptop_object: dict[str, Any] | None,
    stored_facts: list[dict[str, Any]],
    manifest_cache: dict[str, dict[str, dict[str, object]]],
    revision: str,
) -> tuple[str, str | None]:
    host_rows: list[dict[str, Any]] = []
    if not rebuilt.get("withheld"):
        try:
            host_rows = await _ingested_rows(
                catalog=catalog,
                raw_workers=raw_workers,
                session_id=session_id,
                owner_id=owner_id,
                raw_spec=raw_spec,
                envelope_id=row["envelope_id"],
                records=rebuilt["records"],
                revision=revision,
                manifest_cache=manifest_cache,
            )
        except ValueError as exc:
            # The wire contract refused the host render: ingest would have rejected it.
            return "mismatch", f"host render fails ingest: {exc}"
    laptop_rows: list[dict[str, Any]] = []
    if laptop_object is not None:
        decoded_render = await render_workers.read(
            laptop_object["object_path"],
            laptop_object["object_hash"],
            lane="background",
            queue_timeout_seconds=READ_QUEUE_SECONDS,
            operation_timeout_seconds=30.0,
        )
        laptop_rows = sorted((_render_row(asdict(record)) for record in decoded_render.spec.records), key=_sort_key)
    if rebuilt.get("withheld") and laptop_rows:
        return "mismatch", "host withheld a render the laptop shipped"
    difference = _first_difference(laptop_rows, host_rows)
    if difference is None:
        stored = sorted(
            (fact["kind"], fact["source_position"], _at(fact["at"]), json.dumps(fact["payload"], sort_keys=True)) for fact in stored_facts
        )
        host_facts = sorted(
            (fact["kind"], fact["source_position"], _at(fact["at"]), json.dumps(fact["payload"], sort_keys=True))
            for fact in _as_ingested_facts(rebuilt.get("facts"), row)
        )
        if stored != host_facts:
            difference = f"provider facts laptop={len(stored)} host={len(host_facts)}"
    return ("match", None) if difference is None else ("mismatch", difference)


_task: asyncio.Task[None] | None = None
_worker: NormalizerWorker | None = None
_context: dict[str, Any] | None = None


def rebuild_context() -> dict[str, Any] | None:
    """The catalog and worker pools the running sweep uses, for an out-of-band host rebuild."""
    return _context


def render_shadow_enabled() -> bool:
    from zerg.config import get_settings

    default = "0" if get_settings().testing else "1"
    return os.getenv("LONGHOUSE_RENDER_SHADOW", default).strip().lower() not in {"0", "false", "no", "off"}


def boot_quiet_seconds() -> float:
    raw = os.getenv("LONGHOUSE_RENDER_SHADOW_BOOT_QUIET_SECONDS", "").strip()
    try:
        return max(0.0, float(raw)) if raw else _DEFAULT_BOOT_QUIET_SECONDS
    except ValueError:
        return _DEFAULT_BOOT_QUIET_SECONDS


async def _sweep(
    catalog: CatalogClient,
    raw_workers: RawObjectWorkerPool,
    render_workers: RenderObjectWorkerPool,
    worker: NormalizerWorker,
    import_gate: HistoryImportGate | None = None,
    *,
    boot_quiet: float = 0.0,
) -> None:
    # The first candidates call after a catalogd start is a full scan of every raw
    # object (1.5M on david010, about 7 s warm). At boot it ran past the projector
    # deadline on the throttled container, so catalogd's reader spent 15 s on a scan
    # it then threw away, beside every reconnecting client's first reads.
    if boot_quiet > 0:
        await asyncio.sleep(boot_quiet)
    backoff: dict[str, float] = {}
    while True:
        try:
            # The shadow re-reads every new session's raw objects through the
            # import's own repair workers; during a first import that is every
            # session, and the import comes first.
            if import_gate is not None and await import_gate.active(datetime.now(UTC)):
                await asyncio.sleep(IMPORT_YIELD_RECHECK_SECONDS)
                continue
            if worker.revision is None:
                try:
                    await worker.probe()
                except NormalizerUnavailable:
                    raise
                except Exception:  # noqa: BLE001 - the first real answer teaches it instead
                    logger.warning("Render shadow could not probe the normalizer revision", exc_info=True)
            now = time.monotonic()
            for session_id in [key for key, until in backoff.items() if until <= now]:
                del backoff[session_id]
            listed = (
                await catalog.call(
                    "render.shadow.candidates.v2",
                    {"limit": min(100, SWEEP_BATCH + len(backoff)), "revision": worker.revision},
                )
            ).get("sessions") or []
            candidates = [candidate for candidate in listed if str(candidate["session_id"]) not in backoff][:SWEEP_BATCH]
            for candidate in candidates:
                session_id = str(candidate["session_id"])
                if not await wait_for_writer_headroom(catalog):
                    logger.info("render shadow paused: catalog writer queue is busy with source and control writes")
                    break
                try:
                    results = await shadow_session(
                        catalog=catalog,
                        raw_workers=raw_workers,
                        render_workers=render_workers,
                        worker=worker,
                        session_id=session_id,
                    )
                    results = await _take_over(
                        catalog=catalog,
                        raw_workers=raw_workers,
                        render_workers=render_workers,
                        worker=worker,
                        session_id=session_id,
                        results=results,
                    )
                    for chunk in range(0, len(results), RECORD_CHUNK):
                        await catalog.call("render.shadow.record.v2", {"results": results[chunk : chunk + RECORD_CHUNK]})
                except (asyncio.CancelledError, NormalizerUnavailable):
                    raise
                except CatalogRemoteError as exc:
                    if exc.retryable and exc.code in {"resource_exhausted", "admission_closed", "deadline_exceeded"}:
                        # Derived work yields to a full or fenced writer; it is
                        # not this session's fault, so no long backoff. A
                        # non-retryable answer (a reply over the frame limit)
                        # would fail the same way again: back off this session.
                        wait = max(SWEEP_PACE_SECONDS, min((exc.retry_after_ms or 0) / 1000.0, 30.0))
                        logger.info(
                            "render shadow session=%s yielded to the catalog writer (%s); retrying in %.0fs", session_id, exc.code, wait
                        )
                        await asyncio.sleep(wait)
                        break
                    logger.exception("Render shadow session=%s failed; retrying after backoff", session_id)
                    backoff[session_id] = time.monotonic() + SESSION_BACKOFF_SECONDS
                    continue
                except Exception:  # noqa: BLE001 - this session waits; the rest of the batch goes on
                    logger.exception("Render shadow session=%s failed; retrying after backoff", session_id)
                    backoff[session_id] = time.monotonic() + SESSION_BACKOFF_SECONDS
                    continue
                logger.info(
                    "render shadow session=%s envelopes=%d outcomes=%s normalizer_peak_rss_kib=%d",
                    session_id,
                    len(results),
                    dict(Counter(row["outcome"] for row in results)),
                    worker.peak_rss_kib,
                )
                await asyncio.sleep(SWEEP_PACE_SECONDS)
            await asyncio.sleep(SWEEP_PACE_SECONDS if candidates else SWEEP_IDLE_SECONDS)
        except asyncio.CancelledError:
            raise
        except NormalizerUnavailable as exc:
            logger.error("Render shadow stopped: %s", exc)
            return
        except Exception:  # noqa: BLE001
            logger.exception("Render shadow sweep tick failed")
            await asyncio.sleep(SWEEP_IDLE_SECONDS)


# Outcomes after which the host's render, not the laptop's, must be served.
TAKEOVER_OUTCOMES = frozenset({"revision_skew", "mismatch"})


async def _take_over(
    *,
    catalog: CatalogClient,
    raw_workers: RawObjectWorkerPool,
    render_workers: RenderObjectWorkerPool,
    worker: NormalizerWorker,
    session_id: str,
    results: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Phase 4: when the laptop render is not what the host would serve, serve the host's.

    A mismatch, a laptop render from another revision, or a witnessed envelope
    the laptop never rendered rebuilds the session into its host generation.
    The envelopes the host rendered are recorded as `host_rendered`.
    """
    if not host_authority_enabled() or not any(row["outcome"] in TAKEOVER_OUTCOMES for row in results):
        return results
    from zerg.services.host_render import HostRenderSkipped
    from zerg.services.host_render import host_rebuild_session

    try:
        rebuilt = await host_rebuild_session(
            catalog=catalog,
            raw_workers=raw_workers,
            render_workers=render_workers,
            worker=worker,
            session_id=session_id,
        )
    except HostRenderSkipped as exc:
        logger.info("host render session=%s skipped: %s", session_id, exc)
        return results
    hosted = set(rebuilt["host_envelopes"])
    kept = set(rebuilt.get("kept_served") or ())
    return [
        {**row, "outcome": "host_rendered", "detail": f"generation {rebuilt['generation_id']} current={rebuilt['current']}"}
        if row["envelope_id"] in hosted and row["outcome"] in TAKEOVER_OUTCOMES
        else {
            **row,
            "detail": f"{row['detail'] or row['outcome']}; kept the served render: the host render from a derived witness drops some of its content",
        }
        if row["envelope_id"] in kept
        else row
        for row in results
    ]


def host_authority_enabled() -> bool:
    from zerg.config import get_settings

    default = "0" if get_settings().testing else "1"
    return os.getenv("LONGHOUSE_HOST_RENDER", default).strip().lower() not in {"0", "false", "no", "off"}


def start_render_shadow() -> bool:
    """Start the paced shadow sweep when enabled and the engine is installed."""
    global _task, _worker, _context
    if _task is not None and not _task.done():
        return True
    if not render_shadow_enabled():
        logger.info("Render shadow disabled by LONGHOUSE_RENDER_SHADOW")
        return False
    if normalizer_binary() is None:
        if os.getenv("LONGHOUSE_RENDER_SHADOW") is None and not os.getenv("LONGHOUSE_NORMALIZER_BIN"):
            # Only the hosted runtime image ships the normalizer (and checks it at build time);
            # a wheel or source install has none and nothing to compare.
            logger.info("Render shadow is off: longhouse-normalizer is not installed")
        else:
            logger.error("Render shadow cannot start: longhouse-normalizer is not installed in this image")
        return False
    from zerg.services.catalogd_supervisor import get_catalogd_projector_client
    from zerg.services.raw_object_workers import get_raw_object_worker_pool
    from zerg.services.render_object_workers import get_render_object_worker_pool

    catalog = get_catalogd_projector_client()
    if catalog is None:
        return False
    try:
        removed = remove_stale_spools()
        if removed:
            logger.info("Render shadow removed %d stale normalizer spools", removed)
    except OSError:
        logger.warning("Render shadow could not clean the normalizer spool directory", exc_info=True)
    _worker = NormalizerWorker()
    _context = {
        "catalog": catalog,
        "raw_workers": get_raw_object_worker_pool(),
        "render_workers": get_render_object_worker_pool(),
    }
    _task = asyncio.create_task(
        _sweep(
            _context["catalog"],
            _context["raw_workers"],
            _context["render_workers"],
            _worker,
            HistoryImportGate(catalog, label="Render shadow", max_yield_seconds=DERIVED_MAX_YIELD_SECONDS),
            boot_quiet=boot_quiet_seconds(),
        ),
        name="render-shadow",
    )
    return True


async def stop_render_shadow() -> None:
    global _task, _worker, _context
    from zerg.services.host_render import close_ingest_normalizer

    await close_ingest_normalizer()
    _context = None
    if _task is not None:
        _task.cancel()
        await asyncio.gather(_task, return_exceptions=True)
    if _worker is not None:
        await _worker.close()
    _task = None
    _worker = None


__all__ = [
    "NormalizerUnavailable",
    "NormalizerWorker",
    "render_shadow_enabled",
    "shadow_session",
    "start_render_shadow",
    "stop_render_shadow",
]
