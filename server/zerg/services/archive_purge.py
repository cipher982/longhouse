"""Purge the archive tier: the older store every transcript used to land in.

The Runtime Host keeps transcripts in two places. Storage-v2 (the live catalog,
immutable object store and search index) is purged by ``data_deletion``. This
module purges the other one: the archive database (``events``, ``source_lines``,
``archive_chunks`` and every other session-keyed table), the per-session archive
chunk directories, content-addressed archive media blobs, and attachment blobs.

It reports counts and then *re-reads* each store to prove it is empty. A purge
that only counts what it deleted cannot notice what it missed.
"""

from __future__ import annotations

import logging
import os
import shutil
from dataclasses import dataclass
from dataclasses import field
from pathlib import Path
from typing import Callable
from typing import Iterable

from sqlalchemy import Table
from sqlalchemy import delete
from sqlalchemy import func
from sqlalchemy import select
from sqlalchemy.orm import Session

from zerg.config import get_settings
from zerg.database import Base
from zerg.database import get_session_factory
from zerg.models.agents import AgentSession
from zerg.models.agents import MediaObject
from zerg.models.agents import SessionMediaRef
from zerg.services.media_store import absolute_media_path
from zerg.services.session_input_attachments import attachment_blob_root

logger = logging.getLogger(__name__)

_BATCH = 2000
# Columns that tie a row to a session. ``session_edges`` carries both ends.
_SESSION_COLUMNS = ("session_id", "source_session_id", "target_session_id")


@dataclass
class ArchivePurgeResult:
    rows_deleted: dict[str, int] = field(default_factory=dict)
    chunk_directories_removed: int = 0
    attachment_directories_removed: int = 0
    media_blobs_deleted: int = 0
    media_blobs_retained_shared: int = 0
    bytes_freed: int = 0
    # What a re-read still found. Empty means the tier is verifiably empty.
    remaining: dict[str, int] = field(default_factory=dict)
    errors: list[str] = field(default_factory=list)

    @property
    def total_rows_deleted(self) -> int:
        return sum(self.rows_deleted.values())

    @property
    def verified_empty(self) -> bool:
        return not self.remaining and not self.errors


def _session_tables() -> list[tuple[Table, list[str]]]:
    """Every mapped table that has a session column, children before parents."""

    found: list[tuple[Table, list[str]]] = []
    for table in Base.metadata.sorted_tables:
        columns = [name for name in _SESSION_COLUMNS if name in table.c]
        if columns and table.name != AgentSession.__tablename__:
            found.append((table, columns))
    found.reverse()  # dependents first
    return found


def all_archive_session_ids(db: Session) -> set[str]:
    """Every session id any archive table still mentions (whole-account purge)."""

    ids: set[str] = set()
    for table, columns in _session_tables():
        for name in columns:
            for (value,) in db.execute(select(table.c[name]).where(table.c[name].is_not(None)).distinct()):
                ids.add(str(value))
    for (value,) in db.execute(select(AgentSession.id)):
        ids.add(str(value))
    return ids


def archive_database_factory() -> Callable[[], Session] | None:
    """The older archive database, or None where this process has none.

    Hosted tenants run on the live catalog alone and never open the retired
    database, so there is nothing in it to purge or export.
    """

    try:
        return get_session_factory()
    except ValueError:
        return None


def purge_archive_sessions(
    session_ids: Iterable[str] | None,
    *,
    session_factory: Callable[[], Session] | None = None,
) -> ArchivePurgeResult:
    """Remove these sessions from the archive tier, or everything when ``None``.

    ``None`` is the whole-account path: it also sweeps chunk directories and
    media rows no table still names, which is where orphans live.
    """

    result = ArchivePurgeResult()
    factory = session_factory or archive_database_factory()
    whole_account = session_ids is None
    ids: set[str] = set() if session_ids is None else {str(value) for value in session_ids}
    try:
        if factory is not None:
            with factory() as db:
                if session_ids is None:
                    ids = all_archive_session_ids(db)
                _purge_rows_and_media(db, ids, result, whole_account=whole_account)
    except Exception as exc:  # noqa: BLE001 - reported per tier, never swallowed
        logger.exception("archive purge failed")
        result.errors.append(f"archive database purge failed: {type(exc).__name__}: {exc}")
        return result

    try:
        _purge_files(ids, result, whole_account=whole_account)
    except OSError as exc:
        result.errors.append(f"archive files purge failed: {exc}")
    _verify(ids, result, factory, whole_account=whole_account)
    return result


def _purge_rows_and_media(db: Session, ids: set[str], result: ArchivePurgeResult, *, whole_account: bool) -> None:
    id_list = sorted(ids)
    # Media first: once the ref rows are gone nothing can say what to retire.
    media_hashes: set[str] = set()
    for chunk in _chunks(id_list, 500):
        for (digest,) in db.execute(select(SessionMediaRef.media_sha256).where(SessionMediaRef.session_id.in_(chunk))):
            media_hashes.add(str(digest))
        for (digest,) in db.execute(select(MediaObject.sha256).where(MediaObject.first_seen_session_id.in_(chunk))):
            media_hashes.add(str(digest))

    for table, columns in _session_tables():
        deleted = _delete_matching(db, table, columns, id_list)
        if deleted:
            result.rows_deleted[table.name] = result.rows_deleted.get(table.name, 0) + deleted
    for chunk in _chunks(id_list, 500):
        count = db.execute(delete(AgentSession).where(AgentSession.id.in_(chunk))).rowcount or 0
        if count:
            result.rows_deleted["sessions"] = result.rows_deleted.get("sessions", 0) + count
    db.commit()

    if whole_account:
        for (digest,) in db.execute(select(MediaObject.sha256)):
            media_hashes.add(str(digest))
    _retire_media(db, media_hashes, result)
    db.commit()


def _delete_matching(db: Session, table: Table, columns: list[str], id_list: list[str]) -> int:
    """Delete in bounded batches so one huge session cannot hold the writer."""

    total = 0
    primary_keys = list(table.primary_key.columns)
    for chunk in _chunks(id_list, 500):
        condition = None
        for name in columns:
            part = table.c[name].in_(chunk)
            condition = part if condition is None else condition | part
        if len(primary_keys) == 1:
            pk = primary_keys[0]
            while True:
                batch = [row[0] for row in db.execute(select(pk).where(condition).limit(_BATCH))]
                if not batch:
                    break
                total += db.execute(delete(table).where(pk.in_(batch))).rowcount or 0
                db.commit()
        else:
            total += db.execute(delete(table).where(condition)).rowcount or 0
            db.commit()
    return total


def _retire_media(db: Session, hashes: set[str], result: ArchivePurgeResult) -> None:
    for digest in sorted(hashes):
        row = db.get(MediaObject, digest)
        still_referenced = db.execute(
            select(func.count()).select_from(SessionMediaRef).where(SessionMediaRef.media_sha256 == digest)
        ).scalar_one()
        if row is None:
            continue
        if still_referenced:
            result.media_blobs_retained_shared += 1
            continue
        paths = [absolute_media_path(row)]
        thumbnail = db.get(MediaObject, row.thumbnail_sha256) if row.thumbnail_sha256 else None
        if thumbnail is not None:
            thumb_refs = db.execute(
                select(func.count()).select_from(SessionMediaRef).where(SessionMediaRef.media_sha256 == thumbnail.sha256)
            ).scalar_one()
            if not thumb_refs:
                paths.append(absolute_media_path(thumbnail))
                db.delete(thumbnail)
        db.delete(row)
        db.flush()
        for path in paths:
            try:
                size = path.stat().st_size
                path.unlink()
                result.bytes_freed += size
                result.media_blobs_deleted += 1
            except FileNotFoundError:
                continue


def _purge_files(ids: set[str], result: ArchivePurgeResult, *, whole_account: bool) -> None:
    archive_root = Path(get_settings().archive_root)
    tenants = archive_root / "tenants"
    if tenants.is_dir():
        if whole_account:
            result.bytes_freed += _tree_size(tenants)
            result.chunk_directories_removed += sum(1 for _ in tenants.glob("*/sessions/*"))
            shutil.rmtree(tenants)
        else:
            for session_dir in tenants.glob("*/sessions/*"):
                if session_dir.name in ids:
                    result.bytes_freed += _tree_size(session_dir)
                    shutil.rmtree(session_dir)
                    result.chunk_directories_removed += 1
    orphans = archive_root / "orphans"
    if whole_account and orphans.is_dir():
        shutil.rmtree(orphans)

    attachments = attachment_blob_root()
    if attachments.is_dir():
        for directory in attachments.iterdir():
            if directory.is_dir() and (whole_account or directory.name in ids):
                result.bytes_freed += _tree_size(directory)
                shutil.rmtree(directory)
                result.attachment_directories_removed += 1


def _verify(ids: set[str], result: ArchivePurgeResult, factory: Callable[[], Session] | None, *, whole_account: bool) -> None:
    id_list = sorted(ids)
    try:
        with factory() if factory is not None else _NoDatabase() as db:
            for table, columns in _session_tables():
                left = 0
                for chunk in _chunks(id_list, 500):
                    for name in columns:
                        left += db.execute(select(func.count()).select_from(table).where(table.c[name].in_(chunk))).scalar_one()
                if left:
                    result.remaining[table.name] = left
            sessions_left = 0
            for chunk in _chunks(id_list, 500):
                sessions_left += db.execute(select(func.count()).select_from(AgentSession).where(AgentSession.id.in_(chunk))).scalar_one()
            if sessions_left:
                result.remaining["sessions"] = sessions_left
            if whole_account:
                media_left = db.execute(select(func.count()).select_from(MediaObject)).scalar_one()
                if media_left:
                    result.remaining["media_objects"] = media_left
    except Exception as exc:  # noqa: BLE001
        result.errors.append(f"could not re-read the archive database to verify: {exc}")

    archive_root = Path(get_settings().archive_root)
    left_dirs = [p for p in (archive_root / "tenants").glob("*/sessions/*") if whole_account or p.name in ids]
    if left_dirs:
        result.remaining["archive_chunk_directories"] = len(left_dirs)
    attachments = attachment_blob_root()
    if attachments.is_dir():
        left_attach = [p for p in attachments.iterdir() if p.is_dir() and (whole_account or p.name in ids)]
        if left_attach:
            result.remaining["attachment_directories"] = len(left_attach)


class _NoDatabase:
    """Stands in for a missing archive database: every table reads as empty."""

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False

    def execute(self, *args, **kwargs):
        class _Zero:
            def scalar_one(self):
                return 0

        return _Zero()


def _chunks(values: list[str], size: int) -> Iterable[list[str]]:
    for start in range(0, len(values), size):
        yield values[start : start + size]


def _tree_size(path: Path) -> int:
    total = 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            try:
                total += (Path(root) / name).stat().st_size
            except OSError:
                continue
    return total


__all__ = ["ArchivePurgeResult", "all_archive_session_ids", "purge_archive_sessions"]
