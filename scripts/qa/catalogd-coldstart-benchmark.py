#!/usr/bin/env python3
"""How slow are ingest commits while a freshly started catalogd does its startup work?

Run by hand: a latency benchmark against a copy-shaped catalog, the dogfood
deploy pattern in miniature. Wiring it to CI would gate merges on the speed of
whatever machine happened to run them.

Each run reflink-copies --catalog next to itself (btrfs/xfs make that instant;
elsewhere it is a plain copy), starts `python -m zerg.catalogd` on the copy and,
the moment the socket answers, sends `storage.raw_object.commit.v2` at a fixed
open-loop rate: a commit starts on schedule whether or not the previous one
answered, as Machine Agents flushing a backlog do. Every commit gets the 10 s
budget the envelope route gives it.

The catalogd log says when its startup background work (projector-ledger repair
and planner statistics) ended, so commit latency is reported for the window
while that work ran and for the window after it. The two windows are the
before/after inside one run; a fixed run against an unfixed one is the
before/after of a change.

    cd server && uv run python ../scripts/qa/catalogd-coldstart-benchmark.py \
        --catalog /path/to/copy-shaped/live.db --stale-statistics --runs 2

--stale-statistics clears the per-table statistics stamps in the copy, so every
table is due for a refresh, as on the first deploy of a day or after an index
was added. --evict-cache asks the kernel to drop the copy's cached pages first
(no root needed), as after a host reboot.
"""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import os
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
from datetime import UTC
from datetime import datetime
from pathlib import Path
from uuid import uuid4

SERVER = Path(__file__).resolve().parents[2] / "server"
sys.path.insert(0, str(SERVER))

from zerg.catalogd.client import CatalogClient  # noqa: E402

# The envelope route's budget for this call (_STORAGE_COMMIT_CATALOG_TIMEOUT_SECONDS).
COMMIT_TIMEOUT_SECONDS = 10.0
_STAGE_LINE = re.compile(r"^(\S+Z) .*catalogd startup stage=(\w+) elapsed_ms=([\d.]+)")
_HELD_LINE = re.compile(r"^(\S+Z) .*catalogd writer held for (\d+)ms by (\w+)")


def _commit_params_builder():
    """The envelope builder from the read-split benchmark, so both send the same commit."""

    path = Path(__file__).with_name("catalogd-readsplit-benchmark.py")
    spec = importlib.util.spec_from_file_location("catalogd_readsplit_benchmark", path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module._commit_params


def _copy_catalog(
    source: Path, run_root: Path, *, stale_statistics: bool, evict_cache: bool
) -> Path:
    target = run_root / "live.db"
    result = subprocess.run(
        ["cp", "--reflink=auto", str(source), str(target)],
        check=False,
        capture_output=True,
    )
    if result.returncode != 0:
        shutil.copyfile(source, target)
    for suffix in ("-wal", "-shm"):
        sidecar = source.with_name(source.name + suffix)
        if sidecar.exists():
            shutil.copyfile(sidecar, target.with_name(target.name + suffix))
    if stale_statistics:
        connection = sqlite3.connect(target)
        try:
            columns = {
                row[1] for row in connection.execute("PRAGMA table_info(catalog_meta)")
            }
            if "planner_statistics_json" in columns:
                connection.execute(
                    "UPDATE catalog_meta SET planner_statistics_json = NULL"
                )
                connection.commit()
        finally:
            connection.close()
    if evict_cache:
        fd = os.open(target, os.O_RDONLY)
        try:
            os.fsync(fd)
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        finally:
            os.close(fd)
    return target


def _spawn(database: Path, socket: Path, log_path: Path) -> subprocess.Popen:
    from zerg.services.catalogd_supervisor import _require_rust_catalogd_binary

    log = log_path.open("w")
    return subprocess.Popen(
        [
            str(_require_rust_catalogd_binary()),
            "--database",
            str(database),
            "--socket",
            str(socket),
        ],
        cwd=SERVER,
        env={**os.environ, "LOG_LEVEL": "INFO"},
        stdout=log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )


def _stop(process: subprocess.Popen) -> None:
    if process.poll() is None:
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=30)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()


async def _wait_ready(socket: Path, timeout: float = 600.0) -> None:
    client = CatalogClient(socket, default_timeout_seconds=1.0)
    deadline = time.monotonic() + timeout
    try:
        while True:
            try:
                if (await client.call("ping.v2")).get("ready"):
                    return
            except Exception:
                if time.monotonic() > deadline:
                    raise
            await asyncio.sleep(0.02)
    finally:
        await client.close()


def _log_events(
    log_path: Path,
) -> tuple[dict[str, float], list[tuple[float, int, str]]]:
    """Wall-clock end time of each startup stage, and every writer hold over the slow threshold."""

    stages: dict[str, float] = {}
    holds: list[tuple[float, int, str]] = []
    for line in log_path.read_text(errors="replace").splitlines():
        if match := _STAGE_LINE.match(line):
            stages[match.group(2)] = datetime.fromisoformat(
                match.group(1).replace("Z", "+00:00")
            ).timestamp()
        elif match := _HELD_LINE.match(line):
            at = datetime.fromisoformat(
                match.group(1).replace("Z", "+00:00")
            ).timestamp()
            holds.append((at, int(match.group(2)), match.group(3)))
    return stages, holds


def _summary(samples: list[tuple[float, float, bool]]) -> dict:
    if not samples:
        return {"commits": 0}
    latencies = sorted(latency for _at, latency, _ok in samples)

    def at(q: float) -> float:
        return round(latencies[min(len(latencies) - 1, int(len(latencies) * q))], 1)

    return {
        "commits": len(samples),
        "failed": sum(1 for _at, _latency, ok in samples if not ok),
        "over_1s": sum(1 for latency in latencies if latency > 1_000.0),
        "p50_ms": at(0.50),
        "p95_ms": at(0.95),
        "p99_ms": at(0.99),
        "max_ms": round(latencies[-1], 1),
    }


async def _run(args, run_index: int, commit_params) -> dict:
    run_root = Path(tempfile.mkdtemp(prefix="coldstart-", dir=args.catalog.parent))
    socket_root = Path(
        tempfile.mkdtemp(prefix="lhcs-", dir="/tmp")
    )  # AF_UNIX paths are short
    os.chmod(socket_root, 0o700)
    socket = socket_root / "c.sock"
    log_path = run_root / "catalogd.log"
    process = None
    try:
        database = _copy_catalog(
            args.catalog,
            run_root,
            stale_statistics=args.stale_statistics,
            evict_cache=args.evict_cache,
        )
        now = datetime.now(UTC).replace(microsecond=0)
        sessions = []
        for _ in range(args.sessions):
            epoch = uuid4()
            sessions.append(
                {
                    "session_id": uuid4(),
                    "epoch": epoch,
                    "generation": uuid4(),
                    "source": f"machine-agent/{epoch}.jsonl",
                    "next": 0,
                }
            )
        # Seal every envelope before catalogd starts: sealing is the API
        # process's work, and doing it here would delay the first commit.
        planned = []
        for index in range(int(args.rate * args.duration)):
            session = sessions[index % len(sessions)]
            planned.append(
                (
                    session,
                    commit_params(run_root / "objects", session, session["next"], now),
                )
            )
            session["next"] += 1
        started_wall = time.time()
        process = _spawn(database, socket, log_path)
        await _wait_ready(socket)
        ready_wall = time.time()
        client = CatalogClient(socket, default_timeout_seconds=COMMIT_TIMEOUT_SECONDS)
        # One session's envelopes commit in order on the real route too.
        locks = {id(session): asyncio.Lock() for session in sessions}
        samples: list[tuple[float, float, bool]] = []

        async def commit(session, params) -> None:
            async with locks[id(session)]:
                tick = time.perf_counter()
                at = time.time()
                ok = True
                try:
                    await client.call(
                        "storage.raw_object.commit.v2",
                        params,
                        timeout_seconds=COMMIT_TIMEOUT_SECONDS,
                    )
                except Exception:
                    ok = False
                samples.append((at, (time.perf_counter() - tick) * 1000.0, ok))

        wal_path = database.with_name(database.name + "-wal")
        wal_samples: list[tuple[float, int]] = []

        async def sample_wal() -> None:
            while True:
                try:
                    wal_samples.append((time.time(), wal_path.stat().st_size))
                except OSError:
                    pass
                await asyncio.sleep(0.1)

        wal_sampler = asyncio.create_task(sample_wal())
        load_started = time.monotonic()
        tasks = []
        for index, (session, params) in enumerate(planned):
            delay = load_started + index / args.rate - time.monotonic()
            if delay > 0:
                await asyncio.sleep(delay)
            tasks.append(asyncio.create_task(commit(session, params)))
        await asyncio.gather(*tasks)
        wal_sampler.cancel()
        writer = (await client.call("writer.stats.v2"))["writer"]
        await client.close()

        stages, holds = _log_events(log_path)
        background_end = stages.get("deferred_projector_repair")
        scan_end = stages.get("ensure_projector_states", background_end)
        during = [
            sample
            for sample in samples
            if background_end is None or sample[0] < background_end
        ]
        during_scan = [
            sample for sample in during if scan_end is None or sample[0] < scan_end
        ]
        during_statistics = [
            sample
            for sample in during
            if scan_end is not None and sample[0] >= scan_end
        ]
        after = [
            sample
            for sample in samples
            if background_end is not None and sample[0] >= background_end
        ]
        return {
            "run": run_index,
            "start_to_ready_s": round(ready_wall - started_wall, 2),
            "background_work_s": round(background_end - ready_wall, 2)
            if background_end
            else None,
            "stage_ms": {
                name: round((stamp - ready_wall) * 1000.0)
                for name, stamp in stages.items()
                if name
                in {
                    "ensure_projector_states",
                    "refresh_planner_statistics",
                    "deferred_projector_repair",
                }
            },
            "commits_during_background_work": _summary(during),
            "commits_during_ledger_repair": _summary(during_scan),
            "commits_during_statistics": _summary(during_statistics),
            "commits_after": _summary(after),
            "writer_holds_over_slow_ms": [
                {"at_s": round(at - ready_wall, 2), "ms": ms, "label": label}
                for at, ms, label in holds
                if at >= ready_wall
            ],
            # The WAL file shrinks only when a checkpoint resets it; each drop
            # is one, and the size before it is what that checkpoint flushed.
            "wal_mb": [
                {"at_s": round(at - ready_wall, 1), "mb": round(size / 1e6, 1)}
                for index, (at, size) in enumerate(wal_samples)
                if index == 0 or size != wal_samples[index - 1][1]
            ][: args.wal_points],
            "slow_commits": [
                {"at_s": round(at - ready_wall, 2), "ms": round(latency)}
                for at, latency, _ok in samples
                if latency >= args.slow_ms
            ],
            "writer_commit_label": writer.get("labels", {}).get("commit_raw_object"),
        }
    finally:
        if process is not None:
            _stop(process)
        if args.keep:
            print(f"kept {run_root}", file=sys.stderr)
        else:
            shutil.rmtree(run_root, ignore_errors=True)
        shutil.rmtree(socket_root, ignore_errors=True)


async def main_async(args) -> list[dict]:
    commit_params = _commit_params_builder()
    results = []
    for run_index in range(args.runs):
        result = await _run(args, run_index, commit_params)
        print(json.dumps(result), file=sys.stderr)
        results.append(result)
    return results


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--catalog",
        type=Path,
        required=True,
        help="copy-shaped catalog; never a live one (it is copied, not opened)",
    )
    parser.add_argument(
        "--rate",
        type=float,
        default=4.0,
        help="commits per second (dogfood peaked near 250/min)",
    )
    parser.add_argument(
        "--duration",
        type=float,
        default=30.0,
        help="seconds of load after the socket answers",
    )
    parser.add_argument("--sessions", type=int, default=8)
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument(
        "--stale-statistics",
        action="store_true",
        help="make every table due for a statistics refresh",
    )
    parser.add_argument(
        "--evict-cache",
        action="store_true",
        help="drop the copy's pages from the page cache before start",
    )
    parser.add_argument(
        "--slow-ms",
        type=float,
        default=100.0,
        help="list each commit at least this slow, with its time",
    )
    parser.add_argument(
        "--wal-points", type=int, default=0, help="report the first N WAL size changes"
    )
    parser.add_argument(
        "--keep", action="store_true", help="keep each run's copy and catalogd log"
    )
    args = parser.parse_args()
    args.catalog = args.catalog.expanduser().resolve()
    results = asyncio.run(main_async(args))
    print(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
