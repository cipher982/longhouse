"""Bytes a Runtime Host stores on disk outside the catalog's object accounting.

The catalog sums the content-addressed objects it tracks (raw, render and
media under ``objects-v2``), which is cheap because it is a table total. Every
other file in the data directory also counts against the tenant's stored-byte
ceiling: the catalog and search SQLite databases and their WAL files, the
native-state cache, input attachments, bug reports, the older archive store
and legacy media. Those are measured by walking the data directory on a slow
cadence (``LONGHOUSE_TENANT_DISK_SCAN_SECONDS``, default 300 s) in a worker
thread; ``objects-v2`` is skipped because the catalog already counts it and it
holds millions of files.

SQLite's ``-wal`` and ``-shm`` journals count: the ceiling guards the disk, and
a catalog WAL reached 1.9 GB during a first import on the canary (2026-12-08).
They do not stop an import early any more, because the import budget counts
transcript source bytes, not this scan.

Two paths are left out on purpose: ``exports/`` (a user's own data export is a
temporary copy that expires in a day, and counting it would refuse their sync
for asking for their data) and ``models/`` (a shipped embedding model, not
tenant data).
"""

from __future__ import annotations

import json
import logging
import os
import time
from dataclasses import dataclass
from pathlib import Path

logger = logging.getLogger(__name__)

_DEFAULT_SCAN_SECONDS = 300.0
_UNCOUNTED_NAMES = ("exports", "models")
# The last scan's result, kept in the data directory (and not counted) so a
# restarted host starts from it instead of walking the directory at boot.
LAST_SCAN_FILE_NAME = ".tenant-disk-usage.json"


@dataclass(frozen=True, slots=True)
class DiskUsage:
    bytes: int
    files: int
    scanned_at_monotonic: float
    elapsed_seconds: float


def scan_interval_seconds() -> float:
    raw = os.getenv("LONGHOUSE_TENANT_DISK_SCAN_SECONDS", "").strip()
    try:
        value = float(raw) if raw else _DEFAULT_SCAN_SECONDS
    except ValueError:
        value = _DEFAULT_SCAN_SECONDS
    return max(5.0, value)


def measure_directory_bytes(
    root: Path,
    *,
    skip: frozenset[Path] = frozenset(),
    skip_files: frozenset[str] = frozenset(),
) -> tuple[int, int]:
    """Sum the apparent size of every regular file under ``root``.

    Symlinks are not followed, any directory in ``skip`` (resolved paths) is
    not entered, and a file whose path is in ``skip_files`` is not counted. A
    file or directory that disappears mid-walk is ignored.
    """

    total = 0
    files = 0
    pending = [root]
    while pending:
        directory = pending.pop()
        try:
            entries = os.scandir(directory)
        except OSError:
            continue
        with entries:
            for entry in entries:
                try:
                    if entry.is_dir(follow_symlinks=False):
                        path = Path(entry.path)
                        if path.resolve() not in skip:
                            pending.append(path)
                    elif entry.is_file(follow_symlinks=False):
                        if entry.path in skip_files:
                            continue
                        total += entry.stat(follow_symlinks=False).st_size
                        files += 1
                except OSError:
                    continue
    return total, files


def _uncounted_paths(data_dir: Path) -> frozenset[Path]:
    from zerg.services.data_export import exports_root
    from zerg.services.raw_object_workers import storage_v2_root

    paths = {storage_v2_root(), exports_root(), *(data_dir / name for name in _UNCOUNTED_NAMES)}
    return frozenset(path.expanduser().resolve() for path in paths)


def scan_tenant_disk_usage(data_dir: Path | None = None) -> DiskUsage:
    """Measure the data directory, minus what the catalog counts and the uncounted paths."""

    if data_dir is None:
        from zerg.config import get_settings

        data_dir = get_settings().data_dir
    root = Path(data_dir).expanduser().resolve()
    started = time.monotonic()
    total, files = measure_directory_bytes(root, skip=_uncounted_paths(root), skip_files=frozenset({str(root / LAST_SCAN_FILE_NAME)}))
    finished = time.monotonic()
    usage = DiskUsage(bytes=total, files=files, scanned_at_monotonic=finished, elapsed_seconds=finished - started)
    _write_last_scan(root, usage)
    return usage


def _write_last_scan(root: Path, usage: DiskUsage) -> None:
    path = root / LAST_SCAN_FILE_NAME
    tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
    try:
        tmp.write_text(
            json.dumps({"bytes": usage.bytes, "files": usage.files, "elapsed_seconds": usage.elapsed_seconds, "scanned_at": time.time()})
        )
        os.replace(tmp, path)
    except OSError as exc:
        logger.debug("Could not keep the tenant disk scan: %s", exc)
        tmp.unlink(missing_ok=True)


def last_tenant_disk_scan(data_dir: Path | None = None) -> DiskUsage | None:
    """The previous process's last scan, or None. ``scanned_at_monotonic`` is
    left at 0; the caller decides when the next scan is due."""

    if data_dir is None:
        from zerg.config import get_settings

        data_dir = get_settings().data_dir
    try:
        raw = json.loads((Path(data_dir).expanduser() / LAST_SCAN_FILE_NAME).read_text())
        size, files, elapsed = raw["bytes"], raw["files"], raw.get("elapsed_seconds", 0.0)
    except (OSError, ValueError, TypeError, KeyError):
        return None
    if type(size) is not int or type(files) is not int or size < 0 or files < 0:
        return None
    return DiskUsage(bytes=size, files=files, scanned_at_monotonic=0.0, elapsed_seconds=float(elapsed or 0.0))


__all__ = [
    "LAST_SCAN_FILE_NAME",
    "DiskUsage",
    "last_tenant_disk_scan",
    "measure_directory_bytes",
    "scan_interval_seconds",
    "scan_tenant_disk_usage",
]
