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

Two paths are left out on purpose: ``exports/`` (a user's own data export is a
temporary copy that expires in a day, and counting it would refuse their sync
for asking for their data) and ``models/`` (a shipped embedding model, not
tenant data).

SQLite's ``-wal`` and ``-shm`` files are left out too. They are the journal,
not stored data: on the canary (2026-12-08) the catalog WAL grew to 1.9 GB
during a first import while the catalog itself was 120 MB, then dropped to a
few MB when SQLite reset it. A scan that landed on that peak counted it as
stored history and stopped the import at the import budget with 1.0 GB of
history stored against a 2.5 GiB budget. Free space on the host disk is still
guarded for every write by the disk watermark in ``historical_admission``.
"""

from __future__ import annotations

import logging
import os
import time
from dataclasses import dataclass
from pathlib import Path

logger = logging.getLogger(__name__)

_DEFAULT_SCAN_SECONDS = 300.0
_UNCOUNTED_NAMES = ("exports", "models")
_UNCOUNTED_SUFFIXES = ("-wal", "-shm")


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


def measure_directory_bytes(root: Path, *, skip: frozenset[Path] = frozenset(), skip_suffixes: tuple[str, ...] = ()) -> tuple[int, int]:
    """Sum the apparent size of every regular file under ``root``.

    Symlinks are not followed, any directory in ``skip`` (resolved paths) is
    not entered, and files whose names end in one of ``skip_suffixes`` are not
    counted. A file or directory that disappears mid-walk is ignored.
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
                    elif entry.is_file(follow_symlinks=False) and not entry.name.endswith(skip_suffixes):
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
    """Measure the data directory, minus what the catalog counts, the uncounted paths and SQLite journals."""

    if data_dir is None:
        from zerg.config import get_settings

        data_dir = get_settings().data_dir
    root = Path(data_dir).expanduser().resolve()
    started = time.monotonic()
    total, files = measure_directory_bytes(root, skip=_uncounted_paths(root), skip_suffixes=_UNCOUNTED_SUFFIXES)
    finished = time.monotonic()
    return DiskUsage(bytes=total, files=files, scanned_at_monotonic=finished, elapsed_seconds=finished - started)


__all__ = ["DiskUsage", "measure_directory_bytes", "scan_interval_seconds", "scan_tenant_disk_usage"]
