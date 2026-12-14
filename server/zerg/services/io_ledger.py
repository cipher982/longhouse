"""Where the tenant's disk bytes go, sampled every few minutes, kept across restarts.

The question this answers is write amplification: bytes the tenant writes to
disk for each byte of new transcript it receives. A log-structured ingest path
writes about 1-3x; much more means the design rewrites data, not just the disk
being slow. On 2026-12-10 david010 wrote 2.0 GB in the 43 minutes after a
restart while two machines shipped transcripts, and its catalog file had 2.1M
btrfs extents.

Each sample appends one JSON row to ``<data>/.longhouse-metrics/io-ledger.jsonl``:

- ``cgroup``: the container's own block IO counters (every process, real disk);
- ``processes``: /proc/<pid>/io per process role (catalogd, reader, searchd, api, ...);
- ``catalog_ops``: bytes each catalogd writer operation wrote (WAL appends), and
  the maintenance thread's checkpoints;
- ``ingest``: transcript bytes received and stored since the API process started;
- ``memory``/``pressure``: page-cache residency (limit hits, refaults) and IO/memory stall time;
- ``files``: size and, hourly, btrfs extent count of the databases.

Counters are cumulative per process; ``longhouse-server db io-report`` turns rows
into per-interval deltas and treats a counter going backwards as a restart.
"""

from __future__ import annotations

import asyncio
import fcntl
import json
import logging
import os
import struct
import threading
from datetime import UTC
from datetime import datetime
from itertools import pairwise
from pathlib import Path

from zerg.request_context import ambient_log_fields

logger = logging.getLogger(__name__)

SAMPLE_INTERVAL_SECONDS = 600
# How long after boot the ledger waits before its first sample.
_DEFAULT_BOOT_QUIET_SECONDS = 120.0


def boot_quiet_seconds() -> float:
    raw = os.getenv("LONGHOUSE_IO_LEDGER_BOOT_QUIET_SECONDS", "").strip()
    try:
        return max(0.0, float(raw)) if raw else _DEFAULT_BOOT_QUIET_SECONDS
    except ValueError:
        return _DEFAULT_BOOT_QUIET_SECONDS


EXTENT_SAMPLE_EVERY = 6  # every hour at the default interval
LEDGER_DIR = ".longhouse-metrics"
LEDGER_FILE = "io-ledger.jsonl"
LEDGER_MAX_BYTES = 64 * 1024 * 1024
TRACKED_FILES = ("longhouse-live.db", "longhouse-live.db-wal", "search.db", "search.db-wal", "speed.db")

_FS_IOC_FIEMAP = 0xC020660B
_FIEMAP_HEADER = struct.Struct("=QQLLLL")

# --- ingest counters (API process) -------------------------------------------------

_ingest_lock = threading.Lock()
_ingest = {"envelopes": 0, "source_bytes": 0, "stored_bytes": 0, "wire_bytes": 0, "coalesced_preview_frames": 0}


def record_ingest(*, source_bytes: int, stored_bytes: int, wire_bytes: int = 0) -> None:
    """One committed transcript envelope: its uncompressed records, what was stored, what crossed the wire."""
    with _ingest_lock:
        _ingest["envelopes"] += 1
        _ingest["source_bytes"] += max(0, int(source_bytes))
        _ingest["stored_bytes"] += max(0, int(stored_bytes))
        _ingest["wire_bytes"] += max(0, int(wire_bytes))


def record_coalesced_preview() -> None:
    """One superseded WebSocket frame that needed no catalog transaction."""
    with _ingest_lock:
        _ingest["coalesced_preview_frames"] = _ingest.get("coalesced_preview_frames", 0) + 1


def ingest_snapshot() -> dict[str, int]:
    with _ingest_lock:
        return dict(_ingest)


# --- sampling ---------------------------------------------------------------------


def _read_cgroup_io() -> dict[str, int] | None:
    try:
        text = Path("/sys/fs/cgroup/io.stat").read_text()
    except OSError:
        return None
    totals: dict[str, int] = {}
    for line in text.splitlines():
        for field in line.split()[1:]:
            key, _, value = field.partition("=")
            if value.isdigit():
                totals[key] = totals.get(key, 0) + int(value)
    return totals


def _read_cgroup_memory() -> dict[str, int] | None:
    """Page-cache residency of the tenant: limit hits and refaults say whether hot pages were pushed out."""
    root = Path("/sys/fs/cgroup")
    out: dict[str, int] = {}
    try:
        for line in (root / "memory.events").read_text().splitlines():
            key, _, value = line.partition(" ")
            if key in ("high", "max", "oom_kill"):
                out[f"events_{key}"] = int(value)
        for line in (root / "memory.stat").read_text().splitlines():
            key, _, value = line.partition(" ")
            if key in ("anon", "file", "workingset_refault_file"):
                out[key] = int(value)
        out["current"] = int((root / "memory.current").read_text().strip())
    except (OSError, ValueError):
        return out or None
    return out


def _read_pressure(name: str) -> dict[str, int] | None:
    """Cumulative microseconds some/all tasks in the tenant stalled on ``name`` (io, memory)."""
    try:
        text = Path(f"/sys/fs/cgroup/{name}.pressure").read_text()
    except OSError:
        return None
    out: dict[str, int] = {}
    for line in text.splitlines():
        kind, *fields = line.split()
        for field in fields:
            if field.startswith("total="):
                out[f"{kind}_total_us"] = int(field[6:])
    return out


def _proc_io(pid: str) -> dict[str, int] | None:
    try:
        with open(f"/proc/{pid}/io", "rb") as handle:
            fields = dict(line.split(b":", 1) for line in handle.read().splitlines() if b":" in line)
        return {key.decode(): int(value) for key, value in fields.items()}
    except (OSError, ValueError):
        return None


def _proc_cmdline(pid: str) -> str:
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as handle:
            return handle.read().replace(b"\0", b" ").decode(errors="replace")
    except OSError:
        return ""


def _proc_ppid(pid: str) -> str | None:
    try:
        with open(f"/proc/{pid}/stat", "rb") as handle:
            stat = handle.read().decode(errors="replace")
        return stat.rsplit(")", 1)[1].split()[1]
    except (OSError, IndexError):
        return None


def _own_role(cmdline: str) -> str | None:
    if "zerg.catalogd" in cmdline:
        return "catalog_reader" if "--reader" in cmdline else "catalogd"
    if "zerg.searchd" in cmdline:
        return "searchd"
    if "longhouse-normalizer" in cmdline:
        return "normalizer"
    if "zerg.cli.main serve" in cmdline or "uvicorn" in cmdline:
        return "api"
    return None


def _process_io() -> dict[str, dict[str, int]]:
    """Cumulative IO by process role; a spawned worker counts under its parent's role."""
    pids = [name for name in os.listdir("/proc") if name.isdigit()] if os.path.isdir("/proc") else []
    roles: dict[str, str | None] = {pid: _own_role(_proc_cmdline(pid)) for pid in pids}
    totals: dict[str, dict[str, int]] = {}
    for pid in pids:
        role = roles.get(pid)
        if role is None:
            parent = _proc_ppid(pid)
            parent_role = roles.get(parent) if parent else None
            role = f"{parent_role}_worker" if parent_role else "other"
        io = _proc_io(pid)
        if io is None:
            continue
        bucket = totals.setdefault(role, {"read_bytes": 0, "write_bytes": 0, "rchar": 0, "wchar": 0, "processes": 0})
        for key in ("read_bytes", "write_bytes", "rchar", "wchar"):
            bucket[key] += io.get(key, 0)
        bucket["processes"] += 1
    return totals


def file_extent_count(path: Path) -> int | None:
    """How many extents the filesystem maps for ``path`` (FIEMAP with no extent buffer: a count only)."""
    try:
        with open(path, "rb") as handle:
            request = bytearray(_FIEMAP_HEADER.pack(0, 0xFFFFFFFFFFFFFFFF, 0, 0, 0, 0))
            fcntl.ioctl(handle.fileno(), _FS_IOC_FIEMAP, request, True)
        return int(_FIEMAP_HEADER.unpack(bytes(request))[3])
    except OSError:
        return None


def _files(data_root: Path, *, extents: bool) -> dict[str, dict[str, int | None]]:
    out: dict[str, dict[str, int | None]] = {}
    for name in TRACKED_FILES:
        path = data_root / name
        try:
            size = path.stat().st_size
        except OSError:
            continue
        entry: dict[str, int | None] = {"bytes": size}
        if extents and not name.endswith("-wal"):
            entry["extents"] = file_extent_count(path)
        out[name] = entry
    return out


async def _catalog_ops() -> dict | None:
    from zerg.catalogd.client import CatalogClient
    from zerg.services.catalogd_supervisor import catalogd_paths

    _, socket_path = catalogd_paths()
    client = CatalogClient(socket_path)
    try:
        ping = await client.call("ping.v2", {}, timeout_seconds=5.0)
    except Exception:  # noqa: BLE001 - a busy catalog is a gap in this row, not a failure
        return None
    finally:
        await client.close()
    writer = ping.get("writer_admission") or {}
    return {
        "write_chars_by_op": writer.get("write_chars_by_op") or {},
        "exec_ms_by_op": {label: stats.get("total_exec_ms") for label, stats in (writer.get("labels") or {}).items()},
        "commit_seq": ping.get("commit_seq"),
    }


async def take_sample(data_root: Path, *, extents: bool) -> dict:
    context = ambient_log_fields()
    row: dict = {
        "runtime_epoch": context.get("runtime_epoch"),
        "build_commit": context.get("build_commit"),
        "at": datetime.now(UTC).isoformat(timespec="seconds"),
        "api_pid": os.getpid(),
        "cgroup": _read_cgroup_io(),
        "memory": _read_cgroup_memory(),
        "pressure": {"io": _read_pressure("io"), "memory": _read_pressure("memory")},
        "processes": await asyncio.to_thread(_process_io),
        "ingest": ingest_snapshot(),
        "catalog": await _catalog_ops(),
        "files": await asyncio.to_thread(_files, data_root, extents=extents),
    }
    return row


def ledger_path(data_root: Path) -> Path:
    return data_root / LEDGER_DIR / LEDGER_FILE


def append_row(data_root: Path, row: dict) -> None:
    path = ledger_path(data_root)
    path.parent.mkdir(mode=0o700, exist_ok=True)
    try:
        if path.stat().st_size > LEDGER_MAX_BYTES:
            path.replace(path.with_suffix(".jsonl.1"))
    except FileNotFoundError:
        pass
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(row, sort_keys=True, separators=(",", ":")) + "\n")


def _log_summary(previous: dict | None, row: dict) -> None:
    if previous is None or previous.get("api_pid") != row.get("api_pid"):
        return
    seconds = (datetime.fromisoformat(row["at"]) - datetime.fromisoformat(previous["at"])).total_seconds() or 1.0
    disk = ((row.get("cgroup") or {}).get("wbytes", 0)) - ((previous.get("cgroup") or {}).get("wbytes", 0))
    source = row["ingest"]["source_bytes"] - previous["ingest"]["source_bytes"]
    logger.info(
        "io_ledger interval_s=%.0f disk_write_bytes=%d transcript_source_bytes=%d amplification=%s",
        seconds,
        disk,
        source,
        f"{disk / source:.1f}" if source > 0 and disk >= 0 else "n/a",
        extra={"event": "io_ledger", "disk_write_bytes": disk, "transcript_source_bytes": source},
    )


async def run_io_ledger_loop(data_root: Path | None = None) -> None:
    """Append one ledger row every ``SAMPLE_INTERVAL_SECONDS``; extents hourly."""
    from zerg.services.raw_object_workers import storage_v2_root

    root = data_root or storage_v2_root().parent
    previous: dict | None = None
    tick = 0
    # The first sample maps the catalog and search databases' extents (FIEMAP
    # over ~24 GB of fragmented files on david010: 1.4 s of CPU). Taken at
    # boot it competed with the first reads of every reconnecting client.
    await asyncio.sleep(boot_quiet_seconds())
    while True:
        try:
            row = await take_sample(root, extents=tick % EXTENT_SAMPLE_EVERY == 0)
            await asyncio.to_thread(append_row, root, row)
            _log_summary(previous, row)
            previous = row
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("io ledger sample failed")
        tick += 1
        await asyncio.sleep(SAMPLE_INTERVAL_SECONDS)


# --- report -----------------------------------------------------------------------


def _delta(new: int | None, old: int | None) -> int | None:
    if new is None or old is None:
        return None
    return new - old if new >= old else None  # backwards: a restart, not negative IO


def _dig(row: dict, path: tuple[str, ...]) -> int | None:
    value: object = row
    for key in path:
        if not isinstance(value, dict):
            return None
        value = value.get(key)
    return value if isinstance(value, int) else None


def summarize(rows: list[dict]) -> dict:
    """Totals over consecutive same-process row pairs; a restart starts a new segment."""
    totals: dict = {
        "rows": len(rows),
        "coalesced_preview_frames": 0,
        "covered_seconds": 0.0,
        "disk_write_bytes": 0,
        "disk_read_bytes": 0,
        "transcript_source_bytes": 0,
        "stored_bytes": 0,
        "wire_bytes": 0,
        "envelopes": 0,
        "process_write_bytes": {},
        "process_read_bytes": {},
        "catalog_write_chars_by_op": {},
    }
    operations = 0
    write_seconds = 0.0
    write_bytes = 0
    for old, new in pairwise(rows):
        if any(old.get(field) != new.get(field) for field in ("api_pid", "runtime_epoch", "build_commit")):
            continue
        seconds = (datetime.fromisoformat(new["at"]) - datetime.fromisoformat(old["at"])).total_seconds()
        if seconds <= 0:
            continue
        totals["covered_seconds"] += seconds
        old_cg, new_cg = old.get("cgroup") or {}, new.get("cgroup") or {}
        writes = _delta(new_cg.get("wios"), old_cg.get("wios"))
        size = _delta(new_cg.get("wbytes"), old_cg.get("wbytes"))
        if writes is not None and size is not None:
            operations += writes
            write_seconds += seconds
            write_bytes += size
        for key, out in (("wbytes", "disk_write_bytes"), ("rbytes", "disk_read_bytes")):
            delta = _delta(new_cg.get(key), old_cg.get(key))
            if delta is not None:
                totals[out] += delta
        for out, path in (
            ("io_full_stall_us", ("pressure", "io", "full_total_us")),
            ("memory_full_stall_us", ("pressure", "memory", "full_total_us")),
            ("workingset_refault_file", ("memory", "workingset_refault_file")),
            ("memory_max_events", ("memory", "events_max")),
        ):
            delta = _delta(_dig(new, path), _dig(old, path))
            if delta is not None:
                totals[out] = totals.get(out, 0) + delta
        for key, out in (
            ("source_bytes", "transcript_source_bytes"),
            ("stored_bytes", "stored_bytes"),
            ("wire_bytes", "wire_bytes"),
            ("envelopes", "envelopes"),
            ("coalesced_preview_frames", "coalesced_preview_frames"),
        ):
            delta = _delta(new["ingest"].get(key), old["ingest"].get(key))
            if delta is not None:
                totals[out] += delta
        for role, io in (new.get("processes") or {}).items():
            before = (old.get("processes") or {}).get(role) or {}
            for key, out in (("write_bytes", "process_write_bytes"), ("read_bytes", "process_read_bytes")):
                delta = _delta(io.get(key), before.get(key))
                if delta is not None:
                    totals[out][role] = totals[out].get(role, 0) + delta
        new_ops = ((new.get("catalog") or {}).get("write_chars_by_op")) or {}
        old_ops = ((old.get("catalog") or {}).get("write_chars_by_op")) or {}
        if new.get("catalog") and old.get("catalog"):
            for label, value in new_ops.items():
                delta = _delta(value, old_ops.get(label, 0))
                if delta is not None:
                    totals["catalog_write_chars_by_op"][label] = totals["catalog_write_chars_by_op"].get(label, 0) + delta
    totals["write_ops"] = operations if write_seconds else None
    totals["write_iops"] = round(operations / write_seconds, 2) if write_seconds else None
    totals["mean_write_bytes"] = round(write_bytes / operations) if operations else None
    totals["write_sample_seconds"] = write_seconds
    source = totals["transcript_source_bytes"]
    totals["amplification"] = round(totals["disk_write_bytes"] / source, 1) if source else None
    totals["catalog_write_chars_by_op"] = dict(sorted(totals["catalog_write_chars_by_op"].items(), key=lambda item: -item[1]))
    files = [row.get("files") for row in rows if row.get("files")]
    totals["files_first"], totals["files_last"] = (files[0], files[-1]) if files else (None, None)
    return totals


def report(rows: list[dict]) -> dict:
    """Compare builds without joining disjoint periods of the same deployment."""
    groups: dict[str, list[dict]] = {}
    for row in rows:
        if commit := row.get("build_commit"):
            groups.setdefault(commit, []).append(row)
    return {**summarize(rows), "by_build": {sha: summarize(group) for sha, group in groups.items()}}


def read_rows(data_root: Path, *, since: datetime | None = None) -> list[dict]:
    rows: list[dict] = []
    for path in (ledger_path(data_root).with_suffix(".jsonl.1"), ledger_path(data_root)):
        try:
            with open(path, encoding="utf-8") as handle:
                for line in handle:
                    try:
                        row = json.loads(line)
                    except ValueError:
                        continue
                    if since is None or datetime.fromisoformat(row["at"]) >= since:
                        rows.append(row)
        except FileNotFoundError:
            continue
    return rows


__all__ = [
    "file_extent_count",
    "ingest_snapshot",
    "read_rows",
    "record_ingest",
    "run_io_ledger_loop",
    "summarize",
    "take_sample",
]
