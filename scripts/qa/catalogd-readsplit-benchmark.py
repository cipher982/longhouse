#!/usr/bin/env python3
"""Does background catalog read load stretch the catalogd writer, with and without the reader process?

Run by hand: a latency benchmark against a temp catalog. Wiring it to CI would
gate merges on the speed of whatever machine happened to run them.

It seeds a temp catalog with sessions of render objects, then runs the same
heartbeat stream (one `machine.heartbeat.apply.v2` every --interval-ms) in up
to three phases, each against a freshly started catalogd so the writer's
rolling stats cover only that phase:

  idle    heartbeats only
  shared  heartbeats + projector-style reads (render object id listing and
          1,000-object manifest reads) sent to catalogd itself, as today
  split   the same reads sent to the read-only reader process
          (`python -m zerg.catalogd --reader`)

The read load runs in its own process so the driver's own GIL does not skew
it. Reported per phase: writer exec time and queue wait for the heartbeat
(catalogd's writer.stats.v2), the heartbeat's client round trip, and the read
throughput the load achieved (so a faster phase is not one that just did less).

    cd server && uv run python ../scripts/qa/catalogd-readsplit-benchmark.py
"""

from __future__ import annotations

import argparse
import asyncio
import json
import multiprocessing
import os
import shutil
import signal
import subprocess
import sys
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import uuid4

SERVER = Path(__file__).resolve().parents[2] / "server"
sys.path.insert(0, str(SERVER))

from zerg.catalogd.client import CatalogClient  # noqa: E402
from zerg.storage_v2.raw_objects import RawObjectSpec  # noqa: E402
from zerg.storage_v2.raw_objects import RawRecord  # noqa: E402
from zerg.storage_v2.raw_objects import seal_raw_object  # noqa: E402
from zerg.storage_v2.render_objects import RenderObjectSpec  # noqa: E402
from zerg.storage_v2.render_objects import RenderRecord  # noqa: E402
from zerg.storage_v2.render_objects import seal_render_object  # noqa: E402

RPC_TIMEOUT = 30.0
HEARTBEAT_LABEL = "apply_machine_heartbeat"
# catalogd keeps the last 256 executions per label (server.py _WRITER_HISTOGRAM_WINDOW).
WRITER_WINDOW = 256
WARMUP_HEARTBEATS = 20


def _commit_params(
    object_root: Path, session: dict, position: int, now: datetime
) -> dict:
    text = f"benchmark envelope {position} " + "lorem ipsum dolor sit amet " * 8
    raw = seal_raw_object(
        object_root,
        RawObjectSpec(
            tenant_id="tenant-a",
            machine_id="bench",
            session_id=session["session_id"],
            provider="codex",
            opaque_source_id=session["source"],
            source_epoch=session["epoch"],
            range_kind="record_ordinal",
            range_start=position,
            range_end=position + 1,
            records=(RawRecord(source_position=position, data=text.encode()),),
        ),
    )
    render = seal_render_object(
        object_root,
        RenderObjectSpec(
            session_id=session["session_id"],
            render_generation=session["generation"],
            parser_revision="bench-v1",
            ordering_revision="semantic-order-v2",
            machine_id="bench",
            provider="codex",
            opaque_source_id=session["source"],
            source_epoch=session["epoch"],
            source_envelope_id=raw.envelope_id,
            records=(
                RenderRecord(
                    event_id=f"event-{raw.envelope_id[:16]}",
                    order_time_us=int(now.timestamp() * 1_000_000) + position,
                    source_position=position,
                    event_subordinal=0,
                    role="user" if position % 2 == 0 else "assistant",
                    content_text=text,
                    thread_id=None,
                    branch_kind="head",
                    raw_record_ordinal=0,
                ),
            ),
        ),
    )
    return {
        "protocol_version": 2,
        "tenant_id": "tenant-a",
        "owner_id": "42",
        "session_id": str(session["session_id"]),
        "machine_id": "bench",
        "provider": "codex",
        "opaque_source_id": session["source"],
        "source_epoch": str(session["epoch"]),
        "predecessor_source_epoch": None,
        "epoch_opened_at": now.isoformat(),
        "range_kind": "record_ordinal",
        "range_start": position,
        "range_end": position + 1,
        "record_hashes": list(raw.record_hashes),
        "envelope_id": raw.envelope_id,
        "object_hash": raw.object_hash,
        "payload_hash": raw.payload_hash,
        "compressed_hash": raw.compressed_hash,
        "object_path": raw.object_path,
        "uncompressed_size": raw.uncompressed_size,
        "compressed_size": raw.compressed_size,
        "provenance_kind": "native",
        "render_state": "ready",
        "media_refs": [],
        "projectors": ["search-v2"],
        "render_manifest": {
            "generation_id": str(session["generation"]),
            "parser_revision": "bench-v1",
            "ordering_revision": "semantic-order-v2",
            "object_id": render.object_id,
            "object_hash": render.object_hash,
            "payload_hash": render.payload_hash,
            "object_path": render.object_path,
            "uncompressed_size": render.uncompressed_size,
            "compressed_size": render.compressed_size,
            "event_count": render.event_count,
            "first_order_key": render.first_order_key,
            "last_order_key": render.last_order_key,
            "user_messages": render.user_messages,
            "assistant_messages": render.assistant_messages,
            "tool_calls": render.tool_calls,
            "abandoned_events": render.abandoned_events,
            "first_user_message_preview": render.first_user_message_preview,
            "last_visible_text_preview": render.last_visible_text_preview,
        },
        "session_facts": {
            "environment": "production",
            "project": "bench",
            "cwd": "/workspace/bench",
            "git_repo": None,
            "git_branch": None,
            "started_at": now.isoformat(),
            "last_activity_at": (now + timedelta(microseconds=position)).isoformat(),
            "ended_at": None,
            "origin_kind": "shadow",
            "hidden_from_default_timeline": False,
            "launch_actor": None,
            "launch_surface": None,
        },
        "sealed_at": now.isoformat(),
    }


def _heartbeat_params(received_at: datetime, lease_sessions: list[str]) -> dict:
    return {
        "heartbeat": {
            "device_id": "bench",
            "received_at": received_at.isoformat(),
            "version": "engine-bench",
            "last_ship_at": None,
            "last_ship_attempt_at": None,
            "last_ship_result": "ok",
            "last_ship_latency_ms": 12,
            "last_ship_http_status": 200,
            "spool_pending": 0,
            "spool_dead": 0,
            "parse_errors_1h": 0,
            "ship_attempts_1h": 2,
            "ship_successes_1h": 2,
            "ship_rate_limited_1h": 0,
            "ship_server_errors_1h": 0,
            "ship_payload_rejections_1h": 0,
            "ship_payload_too_large_1h": 0,
            "ship_retryable_client_errors_1h": 0,
            "ship_connect_errors_1h": 0,
            "ship_latency_p50_ms_1h": 10,
            "ship_latency_p95_ms_1h": 20,
            "disk_free_bytes": 1_000_000,
            "is_offline": 0,
            "raw_json": "{}",
            "sessions_digest": f"digest-{received_at.timestamp()}",
            "sessions_sequence": 9,
        },
        "managed_leases": [
            {
                "session_id": session_id,
                "provider": "codex",
                "machine_id": "bench",
                "sequence": 4,
                "state": "attached",
                "bridge_status": "ready",
                "thread_subscription_status": "subscribed",
                "observed_at": received_at.isoformat(),
                "lease_ttl_ms": 900_000,
            }
            for session_id in lease_sessions
        ],
        "managed_leases_present": True,
        "owner_id": 7,
    }


def _spawn(root: Path, *, reader: bool) -> subprocess.Popen:
    from zerg.services.catalogd_supervisor import _require_rust_catalogd_binary

    socket = root / ("reader.sock" if reader else "catalogd.sock")
    command = [
        str(_require_rust_catalogd_binary()),
        "--database",
        str(root / "live.db"),
        "--socket",
        str(socket),
    ]
    if reader:
        command.append("--reader")
    return subprocess.Popen(
        command,
        cwd=SERVER,
        env={**os.environ, "LOG_LEVEL": "WARNING"},
        start_new_session=True,
    )


async def _wait_ready(socket: Path, timeout: float = 60.0) -> None:
    client = CatalogClient(socket, default_timeout_seconds=1.0)
    deadline = time.monotonic() + timeout
    while True:
        try:
            if (await client.call("ping.v2")).get("ready"):
                return
        except Exception:
            if time.monotonic() > deadline:
                raise
        await asyncio.sleep(0.05)


def _stop(process: subprocess.Popen) -> None:
    if process.poll() is None:
        process.send_signal(signal.SIGTERM)
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


async def _seed(root: Path, *, sessions: int, objects: int) -> list[dict]:
    client = CatalogClient(root / "catalogd.sock", default_timeout_seconds=RPC_TIMEOUT)
    now = datetime.now(UTC).replace(microsecond=0)
    seeded = []
    for _ in range(sessions):
        epoch = uuid4()
        session = {
            "session_id": uuid4(),
            "epoch": epoch,
            "generation": uuid4(),
            "source": f"machine-agent/{epoch}.jsonl",
        }
        receipt = None
        for position in range(objects):
            receipt = await client.call(
                "storage.raw_object.commit.v2",
                _commit_params(root / "objects", session, position, now),
            )
        seeded.append(
            {
                "session_id": str(session["session_id"]),
                "generation_id": str(session["generation"]),
                "revision": int(str(receipt["receipt"]["commit_seq"])),
            }
        )
    return seeded


async def _read_load(
    socket: str, sessions: list[dict], workers: int, stop_at: float, out
) -> None:
    client = CatalogClient(Path(socket), default_timeout_seconds=RPC_TIMEOUT)
    counts = {"reads": 0, "objects": 0, "errors": 0}

    async def worker(index: int) -> None:
        turn = index
        while time.monotonic() < stop_at:
            session = sessions[turn % len(sessions)]
            turn += 1
            try:
                ids = await client.call(
                    "storage.session.render_objects.ids.v2",
                    {
                        "session_id": session["session_id"],
                        "generation_id": session["generation_id"],
                        "snapshot_revision": session["revision"],
                        "after_object_id": None,
                        "limit": 20_000,
                    },
                )
                object_ids = ids["object_ids"]
                for start in range(0, len(object_ids), 1_000):
                    if time.monotonic() >= stop_at:
                        break
                    page = await client.call(
                        "storage.session.render_objects.read.v2",
                        {
                            "session_id": session["session_id"],
                            "generation_id": session["generation_id"],
                            "snapshot_revision": session["revision"],
                            "object_ids": object_ids[start : start + 1_000],
                        },
                    )
                    counts["reads"] += 1
                    counts["objects"] += len(page.get("objects", []))
                counts["reads"] += 1
            except Exception:
                counts["errors"] += 1
                await asyncio.sleep(0.01)

    started = time.monotonic()
    await asyncio.gather(*(worker(index) for index in range(workers)))
    counts["seconds"] = round(time.monotonic() - started, 3)
    out.put(counts)


def _read_load_process(
    socket: str, sessions: list[dict], workers: int, stop_at_wall: float, out
) -> None:
    stop_at = time.monotonic() + (stop_at_wall - time.time())
    asyncio.run(_read_load(socket, sessions, workers, stop_at, out))


def _percentiles(samples: list[float]) -> dict[str, float]:
    if not samples:
        return {}
    ordered = sorted(samples)

    def at(q: float) -> float:
        return round(ordered[min(len(ordered) - 1, int(len(ordered) * q))], 2)

    return {
        "p50": at(0.50),
        "p95": at(0.95),
        "p99": at(0.99),
        "max": round(ordered[-1], 2),
    }


async def _phase(root: Path, name: str, sessions: list[dict], args) -> dict:
    catalogd = _spawn(root, reader=False)
    reader = _spawn(root, reader=True) if name == "split" else None
    load = None
    try:
        await _wait_ready(root / "catalogd.sock")
        if reader is not None:
            await _wait_ready(root / "reader.sock")
        client = CatalogClient(
            root / "catalogd.sock", default_timeout_seconds=RPC_TIMEOUT
        )
        lease_sessions = [str(uuid4()) for _ in range(args.leases)]
        base = datetime.now(UTC).replace(microsecond=0) + timedelta(days=1)
        # Warm the heartbeat path before measuring; the writer's 256-sample
        # window then holds only measured heartbeats when --heartbeats is 256.
        for index in range(WARMUP_HEARTBEATS):
            await client.call(
                "machine.heartbeat.apply.v2",
                _heartbeat_params(base + timedelta(milliseconds=index), lease_sessions),
            )

        duration = args.heartbeats * args.interval_ms / 1000.0 + 1.0
        queue: multiprocessing.Queue = multiprocessing.Queue()
        if name != "idle":
            target = root / ("reader.sock" if name == "split" else "catalogd.sock")
            load = multiprocessing.Process(
                target=_read_load_process,
                args=(
                    str(target),
                    sessions,
                    args.read_workers,
                    time.time() + duration + 0.5,
                    queue,
                ),
            )
            load.start()
            await asyncio.sleep(0.5)  # let the load reach steady state

        rtts: list[float] = []
        for index in range(args.heartbeats):
            tick = time.perf_counter()
            await client.call(
                "machine.heartbeat.apply.v2",
                _heartbeat_params(
                    base + timedelta(seconds=1, milliseconds=index), lease_sessions
                ),
            )
            rtt = (time.perf_counter() - tick) * 1000.0
            rtts.append(rtt)
            await asyncio.sleep(max(0.0, args.interval_ms / 1000.0 - rtt / 1000.0))

        stats = await client.call("writer.stats.v2")
        label = stats["writer"]["labels"].get(HEARTBEAT_LABEL, {})
        load_counts = None
        if load is not None:
            load_counts = await asyncio.to_thread(queue.get, True, 60)
            await asyncio.to_thread(load.join, 30)
        return {
            "phase": name,
            "heartbeats": args.heartbeats,
            "writer_exec_ms": label.get("exec_ms"),
            "writer_queue_wait_ms": label.get("queue_wait_ms"),
            "client_rtt_ms": _percentiles(rtts),
            "read_load": load_counts,
        }
    finally:
        if load is not None and load.is_alive():
            load.terminate()
            load.join()
        for process in (reader, catalogd):
            if process is not None:
                _stop(process)


async def main_async(args) -> list[dict]:
    root = Path("/tmp") / f"lhrsb-{uuid4().hex[:8]}"
    root.mkdir(mode=0o700)
    try:
        catalogd = _spawn(root, reader=False)
        try:
            await _wait_ready(root / "catalogd.sock")
            started = time.monotonic()
            sessions = await _seed(root, sessions=args.sessions, objects=args.objects)
            print(
                f"seeded {args.sessions}x{args.objects} objects in {time.monotonic() - started:.1f}s",
                file=sys.stderr,
            )
        finally:
            _stop(catalogd)
        results = []
        for _ in range(args.rounds):
            for phase in args.phases.split(","):
                result = await _phase(root, phase, sessions, args)
                print(json.dumps(result), file=sys.stderr)
                results.append(result)
        return results
    finally:
        shutil.rmtree(root, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--sessions", type=int, default=2)
    parser.add_argument(
        "--objects", type=int, default=2_000, help="render objects per session"
    )
    parser.add_argument(
        "--heartbeats",
        type=int,
        default=WRITER_WINDOW,
        help="per phase; at most the writer's 256-sample window",
    )
    parser.add_argument("--interval-ms", type=float, default=25.0)
    parser.add_argument(
        "--leases", type=int, default=8, help="managed leases per heartbeat"
    )
    parser.add_argument(
        "--read-workers", type=int, default=4, help="concurrent projector-style readers"
    )
    parser.add_argument("--phases", default="idle,shared,split")
    parser.add_argument("--rounds", type=int, default=1)
    args = parser.parse_args()
    if not 1 <= args.heartbeats <= WRITER_WINDOW:
        parser.error(
            f"--heartbeats must be 1..{WRITER_WINDOW}: catalogd's writer stats keep only the last {WRITER_WINDOW}"
        )
    if args.heartbeats < WRITER_WINDOW:
        print(
            f"note: writer percentiles include {WRITER_WINDOW - args.heartbeats} warm-up heartbeats",
            file=sys.stderr,
        )
    results = asyncio.run(main_async(args))
    print(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
