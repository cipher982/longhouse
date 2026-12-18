#!/usr/bin/env python3
"""Measure a real Claude-history import through a disposable Runtime Host.

Local invocations own one Runtime Host, one Toxiproxy, one scratch HOME, and one
Machine Agent. Remote invocations use an existing disposable Runtime Host and a
pre-minted device token. Results are JSON only; the scratch tree is removed in
``finally``.

While the import runs, a live probe appends a marker to a fresh transcript every
few seconds and times append-to-readable on the host, so the result shows what a
live session experiences under import load (SLA: p95 under 10 s).

Service levels the product holds while an onboarding import runs in the
background (p95 target / hard boundary; measure under import load, not idle):
timeline first page 300 ms / 1 s; session detail first page 500 ms / 2 s; cold
session first page 1 s / 5 s; recent lexical search 500 ms / 2 s; all-history
lexical search 1 s / 5 s; append to durable ack 2 s / 10 s; ack to canonical UI
visibility 250 ms / 1 s.

How to compare runs: run-to-run spread on a shared host is about 15%, and a
single end-to-end p99 is not comparable between runs (two probes of provably
faster code gave 396 ms and 772 ms). Compare per-stage timings and writer
holds instead. Other tenants
restarting on the same host share its disk and distort a concurrent bench.

Examples:
  python3 scripts/qa/import_bench.py --name baseline-shaped \
    --image ghcr.io/cipher982/longhouse-runtime:<baseline-sha> --shaped
  python3 scripts/qa/import_bench.py --name candidate-unshaped \
    --image ghcr.io/cipher982/longhouse-runtime:6b66fcddb
  python3 scripts/qa/import_bench.py --name hosted-rehearsal \
    --remote-url https://w22-rehearsal.longhouse.ai --token-file /tmp/token \
    --engine-bin "$(command -v longhouse-engine)"
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import http.client as http_client
import json
import os
import re
import secrets
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
# Override on hosts whose /tmp is small (cube: a 2 GB RAM disk); --seed-data is
# reflinked only when the scratch is on the same filesystem as the seed.
SCRATCH_PARENT = Path(os.environ.get("LONGHOUSE_BENCH_SCRATCH", "/tmp/agents/w1-bench"))
RESULTS_PARENT = Path("/tmp/agents/w1-bench-results")
TOXIPROXY_IMAGE = "ghcr.io/shopify/toxiproxy:2.12.0"
DEVICE_ID = "8e447278-31b2-42e2-9518-3713dc9ef6cc"
# The bench's own reads (manifest, readability, live probe) stand in for a person
# reading in a browser, so they use their own token and rate bucket.
READER_DEVICE_ID = "5f0c7c1e-3b9a-4d0e-9c1a-6a2f1d8b7e40"
# One reader token pages the manifest and runs the live probe; the rest carry
# the readability probes. Each request asks about one session and each token is
# paced under the host's 600 reads a minute, so the probe tokens set a floor on
# recent-readable: 288 recent sessions on one token at 5 a second cannot all be
# confirmed in under 58 s however fast the host is (2026-12-08, CPX31 and cube
# both read 68 s that way). Three probe tokens at 8 a second take 12 s.
READER_TOKENS = 4
LIVE_PROBE_INTERVAL_SECONDS = 5.0
MANIFEST_PAGES_PER_SECOND = 3.0
LIVE_PROBE_TIMEOUT_SECONDS = 60.0
# How long after the full import drains to keep waiting for the recent
# sessions to read as open-able before recording recent-readable as missing.
RECENT_AFTER_COMPLETE_SECONDS = 300.0
MEMORY_SAMPLE_INTERVAL_SECONDS = 5.0


def command(*args: str, timeout: int = 120) -> subprocess.CompletedProcess[str]:
    return subprocess.run(args, check=True, text=True, capture_output=True, timeout=timeout)


def docker(*args: str, timeout: int = 120) -> subprocess.CompletedProcess[str]:
    return command("docker", *args, timeout=timeout)


def port() -> int:
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def http(method: str, url: str, payload: dict[str, Any] | None = None, *, bearer: str | None = None,
         token: str | None = None, timeout: int = 15) -> tuple[int, dict[str, Any], dict[str, str]]:
    body = json.dumps(payload).encode() if payload is not None else None
    request = urllib.request.Request(url, data=body, method=method)
    request.add_header("Content-Type", "application/json")
    # Hosted Cloudflare policy admits native Longhouse clients, not urllib's
    # default anonymous user agent. Keep remote benchmark probes on that path.
    request.add_header("User-Agent", "longhouse-engine/0.1")
    if bearer:
        request.add_header("Authorization", f"Bearer {bearer}")
    if token:
        request.add_header("X-Agents-Token", token)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            raw = response.read()
            return response.status, json.loads(raw) if raw else {}, dict(response.headers.items())
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        try:
            value = json.loads(raw) if raw else {}
        except json.JSONDecodeError:
            value = {"raw": raw.decode("utf-8", "replace")}
        return exc.code, value, dict(exc.headers.items())
    except (OSError, http_client.HTTPException) as exc:
        # Connection refused/reset while a container starts is "not ready", not a crash.
        return 0, {"transport_error": f"{type(exc).__name__}: {exc}"}, {}


_WRITER_HELD = re.compile(r"catalogd writer held for (\d+)ms by (\w+)")
_WRITER_STATS = re.compile(r"catalogd writer depth=\d+ peak=(\d+) rejected=(\d+) expired=(\d+) .*exec_p99=(\d+)ms queue_wait_p99=(\d+)ms")


_STAGE_LINE = re.compile(r"\] (\w+) took (\d+(?:\.\d+)?)ms: ([^\n]*)")
_STAGE_PART = re.compile(r"(\w+)=(\d+(?:\.\d+)?)ms")


def catalog_writer_summary(container: str) -> dict[str, Any]:
    """The Runtime Host's own catalogd writer log lines, summarized.

    Slow holds are logged above CATALOGD_WRITER_SLOW_MS (250 ms by default), so
    `slow_holds` counts and sums only those; the periodic stats line carries the
    rolling p99s and the rejected/expired totals.
    """

    logs = subprocess.run(["docker", "logs", container], capture_output=True, text=True, check=False)
    text = logs.stdout + logs.stderr
    holds: dict[str, list[int]] = {}
    for match in _WRITER_HELD.finditer(text):
        holds.setdefault(match.group(2), []).append(int(match.group(1)))
    stats = _WRITER_STATS.findall(text)
    last = stats[-1] if stats else None
    # Stage timers log only above CATALOGD_STAGE_SLOW_MS; run with
    # `--env CATALOGD_STAGE_SLOW_MS=0` to budget every operation by stage.
    stages: dict[str, dict[str, float]] = {}
    counts: dict[str, int] = {}
    for match in _STAGE_LINE.finditer(text):
        label = match.group(1)
        counts[label] = counts.get(label, 0) + 1
        budget = stages.setdefault(label, {})
        budget["total"] = budget.get("total", 0.0) + float(match.group(2))
        for name, value in _STAGE_PART.findall(match.group(3)):
            budget[name] = budget.get(name, 0.0) + float(value)
    return {
        "stage_ms": {label: {"count": counts[label], **{name: round(value) for name, value in sorted(budget.items(), key=lambda item: -item[1])}}
                     for label, budget in sorted(stages.items(), key=lambda item: -item[1]["total"])},
        "slow_holds": {label: {"count": len(values), "total_ms": sum(values), "max_ms": max(values)}
                       for label, values in sorted(holds.items(), key=lambda item: -sum(item[1]))},
        "queue_full_responses": text.count("catalog writer queue is full"),
        "peak_depth_max": max((int(row[0]) for row in stats), default=None),
        "last": None if last is None else {"rejected": int(last[1]), "expired": int(last[2]),
                                           "exec_p99_ms": int(last[3]), "queue_wait_p99_ms": int(last[4])},
    }


def wait_for_health(base_url: str) -> None:
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        status, _body, _headers = http("GET", f"{base_url}/api/readyz", timeout=3)
        if status == 200:
            return
        time.sleep(0.5)
    raise TimeoutError("Runtime Host did not become ready")


def newest_corpus(source: Path, destination: Path, limit_bytes: int) -> dict[str, Any]:
    candidates = [path for path in source.rglob("*.jsonl") if path.is_file() and not path.is_symlink()]
    candidates.sort(key=lambda path: path.stat().st_mtime, reverse=True)
    selected: list[tuple[Path, Path]] = []
    total = 0
    for path in candidates:
        size = path.stat().st_size
        if selected and total + size > limit_bytes:
            continue
        selected.append((path, path.relative_to(source)))
        total += size
        if total >= limit_bytes:
            break
    if not selected:
        raise RuntimeError(f"no Claude JSONL files found under {source}")
    listed = hashlib.sha256()
    for source_file, relative in selected:
        listed.update(f"{relative}\t{source_file.stat().st_size}\n".encode())
        target = destination / ".claude" / "projects" / relative
        target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        shutil.copy2(source_file, target)
    return {"source": str(source), "file_count": len(selected), "bytes": total, "sorted_file_list_sha256": listed.hexdigest()}


def corpus_sessions(home: Path) -> tuple[set[str], set[str]]:
    """Sessions the import must produce, keyed the way the engine keys them.

    A Claude session is one top-level transcript file and its id is the file
    stem. Counting every ``sessionId`` seen inside the lines also counts the
    parents that subagent and resumed transcripts refer to, which never become
    sessions of their own, so the "all imported" set could never be reached.
    """
    all_ids: set[str] = set()
    recent_ids: set[str] = set()
    cutoff = datetime.now(UTC) - timedelta(days=7)
    for path in (home / ".claude" / "projects").glob("*/*.jsonl"):
        has_message = False
        is_recent = False
        with path.open("r", encoding="utf-8", errors="replace") as handle:
            for line in handle:
                try:
                    item = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(item, dict) or item.get("type") not in {"user", "assistant"}:
                    continue
                has_message = True
                stamp = item.get("timestamp")
                if isinstance(stamp, str):
                    try:
                        is_recent = is_recent or datetime.fromisoformat(stamp.replace("Z", "+00:00")) >= cutoff
                    except ValueError:
                        pass
        if has_message:
            # Session ids are UUIDs; the host returns them lowercased even when
            # the transcript file name is uppercase.
            all_ids.add(path.stem.lower())
            if is_recent:
                recent_ids.add(path.stem.lower())
    return all_ids, recent_ids


def interface_rx_bytes(container: str) -> int:
    output = docker("exec", container, "cat", "/proc/net/dev").stdout
    for line in output.splitlines():
        if line.strip().startswith("eth0:"):
            return int(line.split(":", 1)[1].split()[0])
    raise RuntimeError(f"{container} has no eth0 counter")


def container_rss_bytes(container: str) -> int:
    """Read Docker's current resident-memory estimate without host privileges."""
    value = docker("stats", "--no-stream", "--format", "{{.MemUsage}}", container).stdout.split("/")[0].strip()
    match = re.fullmatch(r"([0-9.]+)\s*(B|KiB|MiB|GiB)", value)
    if match is None:
        raise RuntimeError(f"unrecognized Docker memory value: {value!r}")
    number, unit = match.groups()
    scale = {"B": 1, "KiB": 1024, "MiB": 1024**2, "GiB": 1024**3}[unit]
    return int(float(number) * scale)


def projection_lag(data_dir: Path) -> dict[str, int] | None:
    """Sessions each derived projector still owes, read from the live catalog.

    Import time alone rewards leaving projection behind; this is what was left.
    """
    path = data_dir / "longhouse-live.db"
    if not path.exists():
        return None
    try:
        with sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=5) as connection:
            rows = connection.execute("select projector, count(*) from projector_state where projector in ('semantic-v2', 'search-v2') "
                                      "and desired_revision > completed_revision group by projector").fetchall()
    except sqlite3.Error:
        return None
    return {"semantic-v2": 0, "search-v2": 0} | {str(name): int(count) for name, count in rows}


def engine_backlog(db_path: Path) -> dict[str, int] | None:
    if not db_path.exists():
        return None
    try:
        with sqlite3.connect(f"file:{db_path}?mode=ro", uri=True) as connection:
            tables = {row[0] for row in connection.execute("select name from sqlite_master where type='table'")}
            if "pending_source_envelope" not in tables:
                return None
            pending_envelopes = int(connection.execute("select count(*) from pending_source_envelope").fetchone()[0])
            # Released engines before the v1 spool removal still carry spool_queue.
            spool_pending = spool_dead = 0
            if "spool_queue" in tables:
                spool_pending = int(connection.execute("select count(*) from spool_queue where status = 'pending'").fetchone()[0])
                spool_dead = int(connection.execute("select count(*) from spool_queue where status = 'dead'").fetchone()[0])
            return {"pending_envelopes": pending_envelopes, "spool_pending": spool_pending, "spool_dead": spool_dead}
    except sqlite3.Error:
        return None


def readable(base_url: str, token: str, session_id: str) -> tuple[bool, int, float]:
    """(open-able, HTTP status, Retry-After seconds). A user can open a session
    only when its workspace has transcript events; an unknown session is 404."""
    status, workspace, headers = http("GET", f"{base_url}/api/agents/sessions/{session_id}/workspace", token=token)
    items = workspace.get("projection", {}).get("items", []) if status == 200 else []
    ok = isinstance(items, list) and any(
        isinstance(item, dict) and item.get("kind") == "event" and isinstance(item.get("event"), dict) for item in items
    )
    try:
        retry_after = float(headers.get("Retry-After") or headers.get("retry-after") or 0)
    except ValueError:
        retry_after = 0.0
    return ok, status, retry_after


class RecentReadability:
    """Asks for each recent session by id, off the main poll, until all are open-able.

    Probes run on their own thread so a slow pass never holds the poll that
    times the first timeline (one sequential pass of 288 sessions held it for
    76 s on 2026-12-08), and each session is stamped with the time its
    confirming request returned. Sessions the manifest lists are asked about
    first; a few others every OTHERS_EVERY_SECONDS, since offset paging over a
    growing manifest can miss a row. The host allows each device token 600
    reads a minute, and 16 unpaced workers on one token spent that for 50 s on
    the canary, hiding the sessions they were timing: each token here is held
    to RATE_PER_TOKEN, a 429 pauses it for its Retry-After, and several
    tokens spread the reads, the way a person's browser reads outside that
    machine limit.
    """

    WORKERS_PER_TOKEN = 3
    RATE_PER_TOKEN = 8.0
    OTHERS_EVERY_SECONDS = 15.0
    OTHERS_PER_PASS = 20

    def __init__(self, base_url: str, tokens: list[str]) -> None:
        self._base_url = base_url
        self._rate = self.RATE_PER_TOKEN
        self._tokens = list(tokens)
        self._lock = threading.Lock()
        self._session_ids: set[str] = set()
        self._listed: set[str] = set()
        self._confirmed: dict[str, float] = {}
        self._next_request = [0.0] * len(self._tokens)
        self._paused_until = [0.0] * len(self._tokens)
        self._turn = 0
        self.throttled = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, name="recent-readability", daemon=True)
        self._thread.start()

    def track(self, session_ids: set[str], listed: set[str]) -> None:
        """The recent sessions to confirm, and which of them the manifest lists."""
        with self._lock:
            self._session_ids = set(session_ids)
            self._listed = set(listed)

    def confirmed(self) -> set[str]:
        with self._lock:
            return set(self._confirmed)

    def all_confirmed_at(self, session_ids: set[str]) -> float | None:
        """When the last of `session_ids` was confirmed, once every one is."""
        with self._lock:
            if not session_ids or not session_ids <= self._confirmed.keys():
                return None
            return max(self._confirmed[session_id] for session_id in session_ids)

    def stop(self) -> None:
        self._stop.set()
        self._thread.join(timeout=30)

    def _take_turn(self) -> int:
        """Pick the token free soonest and wait for its turn."""
        with self._lock:
            now = time.monotonic()
            index = min(range(len(self._tokens)), key=lambda i: max(self._next_request[i], self._paused_until[i]))
            start = max(now, self._next_request[index], self._paused_until[index])
            self._next_request[index] = start + 1.0 / self._rate
        if start > now:
            time.sleep(start - now)
        return index

    def _probe(self, session_id: str) -> tuple[str, float | None]:
        index = self._take_turn()
        ok, status, retry_after = readable(self._base_url, self._tokens[index], session_id)
        if status == 429:
            with self._lock:
                self.throttled += 1
                self._paused_until[index] = max(self._paused_until[index], time.monotonic() + max(1.0, retry_after))
        return session_id, time.monotonic() if ok else None

    def _run(self) -> None:
        from concurrent.futures import ThreadPoolExecutor

        last_others = 0.0
        with ThreadPoolExecutor(max_workers=self.WORKERS_PER_TOKEN * len(self._tokens)) as pool:
            while not self._stop.is_set():
                with self._lock:
                    pending = self._session_ids - self._confirmed.keys()
                    batch = pending & self._listed
                if time.monotonic() - last_others >= self.OTHERS_EVERY_SECONDS:
                    last_others = time.monotonic()
                    batch |= set(sorted(pending - batch)[: self.OTHERS_PER_PASS])
                for session_id, confirmed_at in pool.map(self._probe, sorted(batch)):
                    if confirmed_at is not None:
                        with self._lock:
                            self._confirmed[session_id] = confirmed_at
                self._stop.wait(0.5)


def container_anon_bytes(container: str) -> int | None:
    """Anonymous (process) memory charged to the container's cgroup.

    Docker's MemUsage counts page cache too, which an import fills with the
    files it writes, so it reads near the limit whatever the processes use.
    `anon` is what the OOM killer weighs against the limit.
    """
    try:
        output = docker("exec", container, "cat", "/sys/fs/cgroup/memory.stat", timeout=15).stdout
    except (subprocess.SubprocessError, OSError):
        return None
    for line in output.splitlines():
        name, _, value = line.partition(" ")
        if name == "anon" and value.strip().isdigit():
            return int(value)
    return None


def container_oom_kills(container: str) -> int | None:
    try:
        output = docker("exec", container, "cat", "/sys/fs/cgroup/memory.events", timeout=15).stdout
    except (subprocess.SubprocessError, OSError):
        return None
    for line in output.splitlines():
        name, _, value = line.partition(" ")
        if name == "oom_kill" and value.strip().isdigit():
            return int(value)
    return None


def engine_scheduler_sample(status_path: Path) -> dict[str, int] | None:
    try:
        scheduler = json.loads(status_path.read_text())["ship_scheduler"]
        return {key: int(scheduler[key]) for key in ("in_flight_backlog", "ready_backlog", "in_flight_live", "backlog_cap")}
    except (OSError, ValueError, KeyError, TypeError):
        return None


def steady_ack_mbyte_s(samples: list[tuple[float, int]], total_bytes: int) -> float | None:
    """MB/s between 10% and 90% of the corpus acknowledged, interpolated.

    Completion time moves in steps of the engine's status-file cadence and
    includes startup and the last file's tail; the middle of the curve is the
    import rate itself.
    """

    def crossing(target: float) -> float | None:
        for (t0, b0), (t1, b1) in zip(samples, samples[1:]):
            if b0 <= target <= b1 and b1 > b0:
                return t0 + (t1 - t0) * (target - b0) / (b1 - b0)
        return None

    low, high = crossing(0.1 * total_bytes), crossing(0.9 * total_bytes)
    if low is None or high is None or high <= low:
        return None
    return round(0.8 * total_bytes / (high - low) / 1e6, 2)


def corpus_import_progress(status_path: Path) -> tuple[int, int] | None:
    """(acknowledged source bytes, fully acknowledged source count) from the engine.

    The live-probe transcript is one more tracked source that keeps growing, so
    the corpus is complete when the complete-source count reaches the corpus
    file count; acknowledged bytes give the throughput curve.
    """
    try:
        progress = json.loads(status_path.read_text())["history_import"]["progress"]
        complete = sum(int(p.get("complete_source_count", 0)) for p in progress["providers"])
        return int(progress["acknowledged_source_bytes"]), complete
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        return None


def visible_sessions(base_url: str, token: str, status_counts: dict[int, int]) -> dict[str, str]:
    """Every imported session, whatever its age.

    The machine session list caps ``days_back`` at 90, so a corpus with older
    history could never read as fully imported through it. The archive manifest
    enumerates up to ten years and pages at 200. Imported unmanaged Claude
    transcripts keep their native UUID as the Longhouse id.
    """
    visible: dict[str, str] = {}
    offset = 0
    while True:
        status, listing, _headers = http(
            "GET",
            f"{base_url}/api/agents/sessions/archive-manifest?days_back=3650&limit=200&offset={offset}&include_test=true&include_automation=true&hide_autonomous=false",
            token=token,
            timeout=30,
        )
        if status in status_counts:
            status_counts[status] += 1
        if status != 200:
            return {}
        sessions = listing.get("sessions", [])
        if not isinstance(sessions, list):
            return {}
        for item in sessions:
            session_id = item.get("id") if isinstance(item, dict) else None
            if isinstance(session_id, str) and session_id:
                visible[session_id.lower()] = session_id
        offset += len(sessions)
        if offset >= int(listing.get("total", 0)) or not sessions:
            return visible


def engine_log_counts(log_dir: Path) -> dict[str, int]:
    """Count backpressure the Machine Agent saw, from its own rolling log.

    ``connect`` always logs through its daily file logger under ``--log-dir``,
    never to stdout. Typed backpressure (envelope 429/503) is logged without a
    status code, so it is counted as its own number; untyped failures carry
    ``returned <status>``. Per-status truth lives in the host access log.
    """
    text = "".join(path.read_text(errors="replace") for path in sorted(log_dir.glob("engine.log*")))
    return {
        "429": len(re.findall(r"returned 429", text)),
        "503": len(re.findall(r"returned 503", text)),
        "typed_backpressure": text.count("archive backpressure observed"),
        "storage_ship_failed": text.count("Storage-v2 ship failed"),
    }


def process_bytes_out(pid: int) -> int | None:
    """Bytes the process has sent on all sockets (macOS ``nettop``), or None."""
    if shutil.which("nettop") is None:
        return None
    try:
        output = command("nettop", "-P", "-L", "1", "-x", "-p", str(pid), "-J", "bytes_out", timeout=15).stdout
    except (subprocess.SubprocessError, OSError):
        return None
    for line in output.splitlines()[1:]:
        fields = line.strip().strip(",").split(",")
        if len(fields) >= 2 and fields[-1].isdigit():
            return int(fields[-1])
    return None


class LiveProbe(threading.Thread):
    """Append to one live transcript and time append-to-readable on the host."""

    def __init__(self, home: Path, base_url: str, token: str) -> None:
        super().__init__(daemon=True)
        self.session_id = str(uuid.uuid4())
        self.path = home / ".claude" / "projects" / "-tmp-import-bench-live-probe" / f"{self.session_id}.jsonl"
        self.base_url, self.token = base_url, token
        self.stop = threading.Event()
        self.latencies: list[float] = []
        # (seconds since the probe started, latency) per append, so a stall
        # reads as a time window rather than only a percentile.
        self.timeline: list[tuple[float, float | None]] = []
        self.started = time.monotonic()
        self.timeouts = 0
        self._parent: str | None = None

    def _append(self, marker: str) -> None:
        line_id = str(uuid.uuid4())
        line = {"parentUuid": self._parent, "isSidechain": False, "type": "user", "userType": "external",
                "message": {"role": "user", "content": marker}, "uuid": line_id,
                "timestamp": datetime.now(UTC).isoformat().replace("+00:00", "Z"), "cwd": "/tmp/import-bench-live-probe",
                "sessionId": self.session_id, "version": "2.1.283", "entrypoint": "cli"}
        self._parent = line_id
        with self.path.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(line) + "\n")

    def run(self) -> None:
        self.path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        sequence = 0
        while not self.stop.is_set():
            marker = f"import-bench-live-probe-{sequence}-{secrets.token_hex(4)}"
            appended = time.monotonic()
            self._append(marker)
            deadline = appended + LIVE_PROBE_TIMEOUT_SECONDS
            seen = False
            while time.monotonic() < deadline and not self.stop.is_set():
                status, page, _headers = http("GET", f"{self.base_url}/api/agents/storage/v2/sessions/{self.session_id}/events?anchor=tail&limit=20",
                                              token=self.token, timeout=10)
                if status == 200 and marker in json.dumps(page):
                    self.latencies.append(round(time.monotonic() - appended, 3))
                    self.timeline.append((round(appended - self.started, 1), self.latencies[-1]))
                    seen = True
                    break
                time.sleep(0.25)
            if not seen and not self.stop.is_set():
                self.timeouts += 1
                self.timeline.append((round(appended - self.started, 1), None))
            sequence += 1
            self.stop.wait(max(0.0, LIVE_PROBE_INTERVAL_SECONDS - (time.monotonic() - appended)))

    def summary(self) -> dict[str, Any]:
        values = sorted(self.latencies)

        def pick(fraction: float) -> float | None:
            return values[min(len(values) - 1, int(len(values) * fraction))] if values else None

        return {"session_id": self.session_id, "samples": len(values), "timeouts": self.timeouts,
                "p50_s": pick(0.5), "p95_s": pick(0.95), "max_s": values[-1] if values else None,
                "timeline": [list(sample) for sample in self.timeline]}


def wait_for_engine_watching(log_dir: Path, engine: subprocess.Popen[Any], timeout: float = 60.0) -> float | None:
    """Seconds until the Machine Agent logs that its file watcher is ready."""

    started = time.monotonic()
    while time.monotonic() - started < timeout:
        if engine.poll() is not None:
            raise RuntimeError(f"Machine Agent exited early ({engine.returncode})")
        for path in log_dir.glob("engine.log*"):
            try:
                if "Daemon ready" in path.read_text(errors="replace"):
                    return round(time.monotonic() - started, 3)
            except OSError:
                continue
        time.sleep(0.1)
    return None


def seed_identity_env(seed_data: Path | None) -> list[str]:
    """The seeded tenant's own identity, so the Runtime Host serves it as itself.

    A seeded catalog belongs to one tenant and owner. Started as tenant
    `default`, every corpus session the seed already holds is refused with
    `session_identity_conflict`, and the owner check refuses to start at all.
    Explicit --env values still override these.
    """

    if seed_data is None:
        return []
    connection = sqlite3.connect(f"file:{seed_data / 'longhouse-live.db'}?mode=ro", uri=True)
    try:
        tenant = connection.execute("SELECT tenant_id FROM raw_objects LIMIT 1").fetchone()
        owner = connection.execute("SELECT email FROM users ORDER BY id LIMIT 1").fetchone()
    finally:
        connection.close()
    env = []
    if tenant and tenant[0]:
        env.append(f"LONGHOUSE_TENANT_ID={tenant[0]}")
    if owner and owner[0]:
        env.append(f"OWNER_EMAIL={owner[0]}")
    return env


def stop_process(process: subprocess.Popen[Any] | None) -> None:
    if process is None or process.poll() is not None:
        return
    os.killpg(process.pid, signal.SIGTERM)
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait(timeout=10)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--name", required=True, help="result label, e.g. candidate-shaped")
    parser.add_argument("--image", help="immutable GHCR image reference for a local Runtime Host")
    parser.add_argument("--image-commit", default=None, help="recorded Runtime Host source commit")
    parser.add_argument("--remote-url", help="existing disposable Runtime Host URL; skips local Docker and Toxiproxy")
    parser.add_argument("--token-file", type=Path, help="device token for --remote-url")
    parser.add_argument("--read-token-file", type=Path, action="append", default=[],
                        help=f"device token of another device for the bench's own reads; give it {READER_TOKENS} times with"
                             " --remote-url (four devices), since the probes' own rate limit otherwise sets recent-readable")
    parser.add_argument("--shaped", action="store_true", help="apply 25ms each-way latency and 2500 KB/s upload")
    parser.add_argument("--corpus-root", type=Path, default=Path.home() / ".claude" / "projects")
    parser.add_argument("--corpus-bytes", type=int, default=1_500_000_000)
    parser.add_argument("--timeout-secs", type=int, default=3_600)
    parser.add_argument("--keep-logs", action="store_true", help="copy the engine logs to /tmp/agents/w1-bench-results")
    parser.add_argument("--seed-data", type=Path,
                        help="tenant data directory to start the local Runtime Host from (copied with a reflink when the "
                             "filesystem supports it, so a production-sized catalog costs no time); without it the host starts empty")
    parser.add_argument("--memory", default="4g", help="local Runtime Host memory limit (docker --memory)")
    parser.add_argument("--cpus", default=None, help="local Runtime Host CPU limit (docker --cpus); default unlimited")
    parser.add_argument("--projection-timeout-secs", type=float, default=300.0,
                        help="after a seeded local import, how long to wait for semantic and search projection to catch up")
    parser.add_argument("--engine-env", action="append", default=[], metavar="KEY=VALUE",
                        help="extra environment for the Machine Agent (repeatable); recorded in the result")
    parser.add_argument("--env", action="append", default=[], metavar="KEY=VALUE",
                        help="extra Runtime Host environment, repeatable (e.g. LONGHOUSE_STORAGE_RAW_LIVE_WORKERS=8)")
    parser.add_argument("--docker-arg", action="append", default=[], metavar="ARG",
                        help="extra `docker run` argument for the local Runtime Host, repeatable; a read-only bind "
                             "mount of server/zerg over /app/zerg runs a server patch on a released image")
    parser.add_argument("--engine-bin", type=Path, help="Machine Agent binary to run, e.g. the installed release; default builds from source")
    args = parser.parse_args()

    if bool(args.remote_url) != bool(args.token_file):
        raise SystemExit("--remote-url and --token-file must be supplied together")
    if not args.remote_url and not args.image:
        raise SystemExit("--image is required without --remote-url")
    if args.remote_url and len(args.read_token_file) < READER_TOKENS:
        raise SystemExit(
            f"--remote-url needs --read-token-file at least {READER_TOKENS} times, one per other device (got {len(args.read_token_file)}): "
            "with fewer, the readability probes' own rate limit, not the host, sets recent-readable "
            "(mint them with scripts/ops/canary_tenant.py mint --device-id <new uuid>)"
        )
    if args.read_token_file and not args.remote_url:
        raise SystemExit("--read-token-file applies only to --remote-url; a local run mints its own")
    if args.remote_url and args.shaped:
        raise SystemExit("--shaped cannot be used with --remote-url")
    if args.seed_data and args.remote_url:
        raise SystemExit("--seed-data applies only to a local Runtime Host")
    if args.seed_data and not args.seed_data.is_dir():
        raise SystemExit(f"seed data is not a directory: {args.seed_data}")
    for item in [*args.env, *args.engine_env]:
        if "=" not in item:
            raise SystemExit(f"--env expects KEY=VALUE, got {item!r}")
    if not args.corpus_root.is_dir():
        raise SystemExit(f"corpus root is not a directory: {args.corpus_root}")
    if not args.remote_url and shutil.which("docker") is None:
        raise SystemExit("missing required executable: docker")
    SCRATCH_PARENT.mkdir(mode=0o700, parents=True, exist_ok=True)
    stamp = f"w1-{uuid.uuid4().hex[:12]}"
    scratch = Path(tempfile.mkdtemp(prefix=f"{stamp}-", dir=SCRATCH_PARENT))
    network, runtime, proxy = f"{stamp}-net", f"{stamp}-runtime", f"{stamp}-proxy"
    engine: subprocess.Popen[Any] | None = None
    engine_log = None
    probe: LiveProbe | None = None
    log_dir = scratch / "engine-logs"
    started = time.monotonic()
    result: dict[str, Any] = {"schema": "longhouse.import_bench.v1", "name": args.name, "image": args.image,
                              "image_commit": args.image_commit, "remote_url": args.remote_url,
                              "shaped": args.shaped, "seed_data": str(args.seed_data) if args.seed_data else None,
                              "memory": args.memory, "cpus": args.cpus, "docker_args": args.docker_arg, "env": sorted(args.env), "engine_env": sorted(args.engine_env), "status": "fail"}
    try:
        home = scratch / "home"
        corpus = newest_corpus(args.corpus_root, home, args.corpus_bytes)
        all_ids, recent_ids = corpus_sessions(home)
        if not all_ids:
            raise RuntimeError("corpus contains no Claude session IDs")
        result["corpus"] = {**corpus, "sessions": len(all_ids), "recent_sessions": len(recent_ids)}
        if args.remote_url:
            base_url = args.remote_url.rstrip("/")
            token = args.token_file.read_text(encoding="utf-8").strip()
            if not token.startswith("zdt_"):
                raise RuntimeError("token file does not contain a device token")
            read_tokens = [path.read_text(encoding="utf-8").strip() for path in args.read_token_file]
            if not all(value.startswith("zdt_") for value in read_tokens):
                raise RuntimeError("a read token file does not contain a device token")
        else:
            host_port, proxy_port, admin_port = port(), port(), port()
            password = secrets.token_urlsafe(24)
            docker("network", "create", network)
            run_extra: list[str] = []
            if args.seed_data:
                data_dir = scratch / "data"
                seed_started = time.monotonic()
                command("cp", "-a", "--reflink=auto", str(args.seed_data), str(data_dir))
                result["seed_copy_s"] = round(time.monotonic() - seed_started, 3)
                run_extra += ["-v", f"{data_dir}:/data"]
            if args.cpus:
                run_extra += ["--cpus", str(args.cpus)]
            run_extra += args.docker_arg
            for item in [*seed_identity_env(args.seed_data), *args.env]:
                run_extra += ["-e", item]
            docker("run", "-d", "--name", runtime, "--network", network, "--memory", args.memory, *run_extra, "-p", f"127.0.0.1:{host_port}:8000",
                   "-e", "AUTH_DISABLED=0", "-e", "SINGLE_TENANT=1", "-e", f"LONGHOUSE_PASSWORD={password}",
                   "-e", "JWT_SECRET=import-bench-jwt-secret", "-e", f"FERNET_SECRET={base64.urlsafe_b64encode(secrets.token_bytes(32)).decode()}",
                   "-e", "INTERNAL_API_SECRET=import-bench-internal-secret", "-e", "LLM_DISABLED=1",
                   "-e", "DATABASE_URL=sqlite:////data/longhouse.db", args.image)
            base_url = f"http://127.0.0.1:{host_port}"
            wait_for_health(base_url)
            status, login, _headers = http("POST", f"{base_url}/api/auth/password", {"password": password})
            if status != 200 or not isinstance(login.get("token"), str):
                raise RuntimeError(f"password login failed: HTTP {status} {login}")
            status, minted, _headers = http("POST", f"{base_url}/api/devices/tokens", {"device_id": DEVICE_ID, "name": stamp}, bearer=login["token"])
            token = minted.get("token")
            if status != 201 or not isinstance(token, str) or not token.startswith("zdt_"):
                raise RuntimeError(f"device-token mint failed: HTTP {status} {minted}")
            # Four reader devices, as the canary gate runs: one pages the
            # manifest and runs the live probe, three carry readability probes.
            read_tokens = []
            for index in range(READER_TOKENS):
                reader_device = str(uuid.uuid5(uuid.UUID(READER_DEVICE_ID), str(index)))
                status, minted, _headers = http("POST", f"{base_url}/api/devices/tokens", {"device_id": reader_device, "name": f"{stamp}-reader-{index}"},
                                                bearer=login["token"])
                read_token = minted.get("token")
                if status != 201 or not isinstance(read_token, str) or not read_token.startswith("zdt_"):
                    raise RuntimeError(f"reader device-token mint failed: HTTP {status} {minted}")
                read_tokens.append(read_token)
        status, capabilities, _headers = http("GET", f"{base_url}/api/agents/storage/v2/capabilities", token=token)
        if status != 200:
            raise RuntimeError(f"storage-v2 capability negotiation failed: HTTP {status} {capabilities}")
        advertised_encodings = capabilities.get("envelope_content_encodings", [])
        if not isinstance(advertised_encodings, list) or not all(isinstance(value, str) for value in advertised_encodings):
            raise RuntimeError(f"invalid envelope encoding capability: {advertised_encodings!r}")
        result["storage_v2_advertised_encodings"] = advertised_encodings
        result["negotiated_envelope_encoding"] = "zstd" if "zstd" in advertised_encodings else "identity"
        # Toxiproxy exists to shape the link. Unshaped, it only added a hop:
        # every run topped out at 19 MB/s on the wire whatever the engine's
        # concurrency, so unshaped runs connect the engine to the host directly.
        if args.shaped and not args.remote_url:
            docker("run", "-d", "--name", proxy, "--network", network, "-p", f"127.0.0.1:{proxy_port}:8666", "-p", f"127.0.0.1:{admin_port}:8474", TOXIPROXY_IMAGE)
            proxy_api = f"http://127.0.0.1:{admin_port}"
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                status, _body, _headers = http("GET", f"{proxy_api}/version")
                if status == 200:
                    break
                time.sleep(0.2)
            else:
                raise TimeoutError("Toxiproxy did not become ready")
            status, _body, _headers = http("POST", f"{proxy_api}/proxies", {"name": "runtime", "listen": "0.0.0.0:8666", "upstream": f"{runtime}:8000"})
            if status not in (200, 201):
                raise RuntimeError(f"Toxiproxy proxy create failed: HTTP {status}")
            if args.shaped:
                toxics = (("latency-down", "latency", "downstream", {"latency": 25, "jitter": 0}),
                          ("latency-up", "latency", "upstream", {"latency": 25, "jitter": 0}),
                          ("bandwidth-up", "bandwidth", "upstream", {"rate": 2500}))
                for name, kind, stream, attributes in toxics:
                    status, _body, _headers = http("POST", f"{proxy_api}/proxies/runtime/toxics", {"name": name, "type": kind, "stream": stream, "attributes": attributes})
                    if status not in (200, 201):
                        raise RuntimeError(f"Toxiproxy toxic create failed: HTTP {status}")
        engine_env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home), "LONGHOUSE_HOME": str(home / ".longhouse"),
                      "XDG_CONFIG_HOME": str(home / ".config"), "XDG_DATA_HOME": str(home / ".local/share"), "CLAUDE_CONFIG_DIR": str(home / ".claude"), "RUST_LOG": "info",
                      **dict(item.split("=", 1) for item in args.engine_env)}
        engine_db = scratch / "engine.db"
        engine_log = (scratch / "engine.log").open("w")
        if args.engine_bin:
            engine_bin = str(args.engine_bin)
        else:
            engine_bin = command(sys.executable, "scripts/build/cargo.py", "artifact", "--profile", "release", "--bin", "longhouse-engine").stdout.strip()
        if not Path(engine_bin).is_file():
            raise RuntimeError(f"Machine Agent binary not found: {engine_bin}")
        result["engine_version"] = command(engine_bin, "--version").stdout.strip()
        wire_start = interface_rx_bytes(runtime) if not args.remote_url else None
        engine_url = f"http://127.0.0.1:{proxy_port}" if args.shaped and not args.remote_url else base_url
        engine = subprocess.Popen([engine_bin, "connect", "--url", engine_url, "--token", token, "--db", str(engine_db),
                                    "--compression", "zstd", "--log-dir", str(log_dir),
                                    "--machine-name", DEVICE_ID], env=engine_env,
                                  stdout=engine_log, stderr=subprocess.STDOUT, start_new_session=True)
        lag_baseline = projection_lag(data_dir) if args.seed_data and not args.remote_url else None
        import_started = time.monotonic()
        # A transcript written before the engine watches is found only by the
        # startup reconciliation, which the engine defers 30 s on purpose. The
        # probe measures the live path, so it starts once the watcher is up;
        # the deferral shows separately as time to first timeline.
        result["engine_watching_s"] = wait_for_engine_watching(log_dir, engine)
        # The first read token pages the manifest and runs the live probe;
        # readability probes take the others.
        read_token = read_tokens[0]
        probe = LiveProbe(home, base_url, read_token)
        probe.start()
        first, recent, complete = None, None, None
        counts = {429: 0, 503: 0}
        deadline = import_started + args.timeout_secs
        # A seeded catalog already holds tens of thousands of sessions, so paging
        # the archive manifest every second is itself load, and corpus ids may
        # already exist there under another machine. Seeded runs instead time the
        # engine's own acknowledged corpus bytes (the live-probe file excluded).
        status_path = home / ".longhouse" / "agent" / "engine-status.json"
        ack_samples: list[tuple[float, int]] = []
        scheduler_samples: list[dict[str, int]] = []
        recent_probe = (
            RecentReadability(base_url, read_tokens[1:])
            if recent_ids and not args.seed_data
            else None
        )
        visible: dict[str, str] = {}
        next_manifest_sweep = 0.0
        recent_readable: set[str] = set()
        recent_session_ids: set[str] = set()
        recent_progress: list[list[float]] = []
        memory_samples: list[tuple[float, int]] = []
        next_memory_sample = 0.0
        while time.monotonic() < deadline:
            if engine.poll() is not None:
                raise RuntimeError(f"Machine Agent exited early ({engine.returncode})")
            if not args.remote_url and time.monotonic() >= next_memory_sample:
                anon = container_anon_bytes(runtime)
                if anon is not None:
                    memory_samples.append((round(time.monotonic() - import_started, 1), anon))
                next_memory_sample = time.monotonic() + MEMORY_SAMPLE_INTERVAL_SECONDS
            if args.seed_data:
                elapsed = round(time.monotonic() - import_started, 3)
                progress = corpus_import_progress(status_path)
                scheduler = engine_scheduler_sample(status_path)
                if scheduler is not None and progress and progress[0]:
                    scheduler_samples.append(scheduler)
                acked, done = progress if progress else (None, 0)
                if acked is not None and (not ack_samples or acked != ack_samples[-1][1]):
                    ack_samples.append((elapsed, acked))
                if first is None and acked:
                    first = elapsed
                if done >= corpus["file_count"]:
                    complete = elapsed
                    break
                time.sleep(1)
                continue
            if time.monotonic() >= next_manifest_sweep:
                visible = visible_sessions(base_url, read_token, counts)
                # Paging the whole manifest every second is 29 reads a second at
                # 5,800 sessions, past the host's 600-a-minute read limit, and a
                # refused page hides everything. Sweep about 3 pages a second.
                next_manifest_sweep = time.monotonic() + max(1.0, (len(visible) // 200 + 1) / MANIFEST_PAGES_PER_SECOND)
            elapsed = round(time.monotonic() - import_started, 3)
            if first is None and any(provider_id in visible for provider_id in all_ids):
                first = elapsed
            # Recent sessions are asked for by id, not found in the manifest:
            # offset paging over a list that grows while it is read skips rows,
            # and on 2026-12-08 it hid 10 of 288 recent sessions for 107 s after
            # they were open-able. Imported Claude transcripts keep their UUID.
            recent_session_ids = {visible.get(provider_id, provider_id) for provider_id in recent_ids}
            all_session_ids = {visible[provider_id] for provider_id in all_ids if provider_id in visible}
            if recent_probe is not None:
                recent_probe.track(recent_session_ids, set(visible.values()))
                recent_readable = recent_probe.confirmed() & recent_session_ids
                confirmed_at = recent_probe.all_confirmed_at(recent_session_ids)
                if recent is None and confirmed_at is not None and len(recent_session_ids) == len(recent_ids):
                    recent = round(confirmed_at - import_started, 3)
            visible_recent = sum(1 for provider_id in recent_ids if provider_id in visible)
            if recent_ids and (not recent_progress or recent_progress[-1][1:] != [visible_recent, len(recent_readable)]):
                # (elapsed, recent sessions in the manifest, recent sessions open-able)
                recent_progress.append([elapsed, visible_recent, len(recent_readable)])
            backlog = engine_backlog(engine_db)
            if complete is None and len(all_session_ids) == len(all_ids) and backlog == {"pending_envelopes": 0, "spool_pending": 0, "spool_dead": 0}:
                complete = elapsed
            # The full import can drain before the last recent session renders
            # (a host render lags its envelope); keep timing recent-readable
            # rather than stop without it.
            if complete is not None and (recent is not None or not recent_ids or time.monotonic() - import_started > complete + RECENT_AFTER_COMPLETE_SECONDS):
                break
            time.sleep(1)
        if recent_probe is not None:
            recent_probe.stop()
            result["readability_probe"] = {"tokens": len(read_tokens[1:]), "throttled": recent_probe.throttled}
        if recent_progress:
            step = max(1, len(recent_progress) // 30)
            result["recent_progress"] = recent_progress[::step] + recent_progress[-1:]
        if recent is None and recent_ids and not args.seed_data:
            result["recent_unreadable"] = sorted(recent_session_ids - recent_readable)[:20] if complete is not None else None
            result["recent_readable_count"] = len(recent_readable)
        if lag_baseline is not None and complete is not None:
            # Projection that falls behind is not a faster import: wait for both
            # projectors to return to the seed's own backlog and time it.
            result["projection_lag_baseline"] = lag_baseline
            result["projection_lag_at_import"] = projection_lag(data_dir)
            projected_deadline = time.monotonic() + args.projection_timeout_secs
            while time.monotonic() < projected_deadline:
                lag = projection_lag(data_dir)
                if lag is not None and all(lag[name] <= lag_baseline[name] for name in lag_baseline):
                    result["time_to_projected_s"] = round(time.monotonic() - import_started, 3)
                    break
                time.sleep(1)
            result["projection_lag_final"] = projection_lag(data_dir)
        # The engine is fresh, so its lifetime socket bytes are the import (the
        # probe's reads are the harness's, not the engine's). A start sample
        # taken before its first socket opens reads as absent, not zero.
        sent = process_bytes_out(engine.pid)
        if sent is not None:
            result["engine_bytes_out"] = sent
            if complete:
                result["engine_wire_mbit_s"] = round(sent * 8 / complete / 1e6, 2)
        if scheduler_samples:
            # Whether the engine keeps its archive slots full: in-flight
            # against the cap, and how much ready work was waiting for a slot.
            result["engine_scheduler"] = {
                key: {
                    "mean": round(sum(sample[key] for sample in scheduler_samples) / len(scheduler_samples), 2),
                    "max": max(sample[key] for sample in scheduler_samples),
                }
                for key in scheduler_samples[0]
            } | {"samples": len(scheduler_samples)}
        if ack_samples:
            # Ten evenly spaced points are enough to see a stall or a slope change.
            step = max(1, len(ack_samples) // 10)
            result["ack_progress"] = [list(sample) for sample in ack_samples[::step]] + [list(ack_samples[-1])]
            result["ack_mbyte_s"] = round(ack_samples[-1][1] / max(ack_samples[-1][0], 0.001) / 1e6, 2)
            steady = steady_ack_mbyte_s(ack_samples, corpus["bytes"])
            if steady is not None:
                result["steady_mbyte_s"] = steady
        result.update({"status": "ok" if complete is not None else "timeout", "wire_bytes_client_to_server": interface_rx_bytes(runtime) - wire_start if wire_start is not None else None,
                       "wire_bytes_note": "remote Runtime Host cannot expose a client wire counter; engine logs and local health retained" if args.remote_url else None,
                       "time_to_first_timeline_s": first, "time_to_recent_readable_s": recent, "time_to_fully_imported_s": complete,
                       "http_status_counts": {str(key): value for key, value in counts.items()}, "engine_backlog": engine_backlog(engine_db),
                        "server_rss_bytes": container_rss_bytes(runtime) if not args.remote_url else None,
                       "server_anon_peak_bytes": max((value for _at, value in memory_samples), default=None),
                       "server_anon_samples": [list(sample) for sample in memory_samples[:: max(1, len(memory_samples) // 20)]],
                       "server_oom_kills": container_oom_kills(runtime) if not args.remote_url else None,
                       "catalog_writer": catalog_writer_summary(runtime) if not args.remote_url else None,
                       "elapsed_s": round(time.monotonic() - started, 3), "import_elapsed_s": round(time.monotonic() - import_started, 3)})
    except Exception as exc:
        result.update({"error": f"{type(exc).__name__}: {exc}", "elapsed_s": round(time.monotonic() - started, 3)})
    finally:
        if probe is not None:
            probe.stop.set()
            probe.join(timeout=15)
            result["live_probe"] = probe.summary()
        stop_process(engine)
        if engine_log is not None:
            engine_log.close()
            result.setdefault("engine_log_counts", engine_log_counts(log_dir))
            if args.keep_logs:
                RESULTS_PARENT.mkdir(mode=0o700, parents=True, exist_ok=True)
                kept = []
                for source in [scratch / "engine.log", *sorted(log_dir.glob("engine.log*"))]:
                    if source.exists():
                        target = RESULTS_PARENT / f"{args.name}.{source.parent.name}.{source.name}"
                        shutil.copy2(source, target)
                        kept.append(str(target))
                result["engine_logs"] = kept
            status_path = home / ".longhouse" / "agent" / "engine-status.json"
            if status_path.exists():
                try:
                    result["engine_local_health"] = json.loads(status_path.read_text())
                except json.JSONDecodeError:
                    result["engine_local_health"] = {"error": "invalid engine-status.json"}
        if args.keep_logs and not args.remote_url:
            RESULTS_PARENT.mkdir(mode=0o700, parents=True, exist_ok=True)
            server_log = RESULTS_PARENT / f"{args.name}.server.log"
            logs = subprocess.run(["docker", "logs", runtime], capture_output=True, text=True, check=False)
            server_log.write_text(logs.stdout + logs.stderr)
            result.setdefault("engine_logs", []).append(str(server_log))
        for container in (proxy, runtime):
            subprocess.run(["docker", "rm", "-f", container], capture_output=True, text=True, check=False)
        subprocess.run(["docker", "network", "rm", network], capture_output=True, text=True, check=False)
        shutil.rmtree(scratch, ignore_errors=True)
        result["cleanup"] = {"scratch_removed": not scratch.exists()}
    print(json.dumps(result, sort_keys=True))
    return 0 if result["status"] == "ok" else 2


if __name__ == "__main__":
    raise SystemExit(main())
