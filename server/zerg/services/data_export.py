"""Owner-scoped export of everything Longhouse holds for one user.

A background job builds one zip in ``<data_dir>/exports/<owner>/<export_id>/``
and records its progress in a ``status.json`` beside it, so the state survives a
restart and a status read never depends on a task still being alive. The
download is owner-only and expires: the zip, which is a full copy of the user's
transcripts, is deleted once ``expires_at`` passes, and deleting a session or the
account deletes every export first.

What goes in the zip:

* ``sessions/<id>/session.json`` and the raw provider transcript records
  (``raw/*.jsonl``, one provider line per line, plus ``raw/index.jsonl``), and
  the session's media files, from the storage-v2 catalog and object store.
* ``sessions/<id>/inputs.jsonl`` every message sent to the session from the web,
  phone or another session, and ``sessions/<id>/inputs/`` the images attached
  to them that are still on disk (attachment blobs are a short-lived delivery
  cache, so older ones are listed but gone).
* ``archive/`` the older archive store: every session-keyed table as JSONL, the
  sealed chunk files, and archive media blobs, when any exist.
* ``manifest.json`` with counts, written last, and ``README.txt``.
"""

from __future__ import annotations

import asyncio
import base64
import json
import logging
import os
import shutil
import zipfile
from dataclasses import asdict
from dataclasses import dataclass
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from uuid import uuid4

from sqlalchemy import select

from zerg.config import get_settings
from zerg.models.agents import AgentSession
from zerg.models.agents import MediaObject
from zerg.services.archive_purge import _session_tables
from zerg.services.archive_purge import archive_database_factory
from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.media_store import absolute_media_path
from zerg.services.raw_object_workers import storage_v2_root
from zerg.services.session_input_attachments import attachment_blob_root
from zerg.storage_v2.object_store import FilesystemImmutableObjectStore
from zerg.storage_v2.raw_objects import read_raw_object_from_store

logger = logging.getLogger(__name__)

EXPORT_TTL = timedelta(hours=24)
_RPC_TIMEOUT = 30.0
_RAW_PAGE = 50
_SESSION_PAGE = 500
_MAX_MEDIA_BYTES = 64 * 1024 * 1024
_ROW_BATCH = 2000
_INPUT_PAGE = 200
_ATTACHMENT_EXTENSIONS = {"image/png": ".png", "image/jpeg": ".jpg", "image/webp": ".webp", "image/gif": ".gif"}

_TASKS: dict[str, asyncio.Task[None]] = {}


class ExportError(RuntimeError):
    pass


@dataclass
class ExportStatus:
    export_id: str
    owner_id: int
    # queued | running | ready | failed | expired
    state: str
    created_at: str
    sessions_total: int = 0
    sessions_done: int = 0
    files_written: int = 0
    bytes_written: int = 0
    finished_at: str | None = None
    expires_at: str | None = None
    filename: str | None = None
    zip_bytes: int | None = None
    error: str | None = None


def exports_root() -> Path:
    override = os.getenv("LONGHOUSE_EXPORT_ROOT")
    return Path(override) if override else get_settings().data_dir / "exports"


def _owner_dir(owner_id: int) -> Path:
    return exports_root() / str(int(owner_id))


def _now() -> datetime:
    return datetime.now(UTC)


def _write_status(directory: Path, status: ExportStatus) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    tmp = directory / "status.json.tmp"
    tmp.write_text(json.dumps(asdict(status)), encoding="utf-8")
    os.replace(tmp, directory / "status.json")


def _read_status(directory: Path) -> ExportStatus | None:
    try:
        raw = json.loads((directory / "status.json").read_text(encoding="utf-8"))
        return ExportStatus(**raw)
    except (OSError, ValueError, TypeError):
        return None


def _normalize(directory: Path, status: ExportStatus) -> ExportStatus:
    """Settle what time and restarts did to a status file."""

    changed = False
    if status.state in {"queued", "running"} and status.export_id not in _TASKS:
        status.state = "failed"
        status.error = "The export was interrupted by a restart. Start it again."
        status.finished_at = _now().isoformat()
        changed = True
    if status.state == "ready" and status.expires_at and datetime.fromisoformat(status.expires_at) <= _now():
        shutil.rmtree(directory / "files", ignore_errors=True)
        status.state = "expired"
        status.filename = None
        changed = True
    if changed:
        _write_status(directory, status)
    return status


def list_exports(owner_id: int) -> list[ExportStatus]:
    root = _owner_dir(owner_id)
    if not root.is_dir():
        return []
    found = []
    for directory in root.iterdir():
        status = _read_status(directory)
        if status is not None and status.owner_id == int(owner_id):
            found.append(_normalize(directory, status))
    return sorted(found, key=lambda item: item.created_at, reverse=True)


def get_export(owner_id: int, export_id: str) -> ExportStatus | None:
    directory = _export_dir(owner_id, export_id)
    status = _read_status(directory) if directory else None
    if status is None or status.owner_id != int(owner_id):
        return None
    return _normalize(directory, status)


def _export_dir(owner_id: int, export_id: str) -> Path | None:
    if not export_id.replace("-", "").isalnum() or len(export_id) > 64:
        return None
    return _owner_dir(owner_id) / export_id


def export_file(owner_id: int, export_id: str) -> Path | None:
    """The zip when the export is ready and unexpired for this owner, else None."""

    status = get_export(owner_id, export_id)
    if status is None or status.state != "ready" or not status.filename:
        return None
    path = _owner_dir(owner_id) / export_id / "files" / status.filename
    return path if path.is_file() else None


def delete_all_exports(owner_id: int) -> int:
    """Remove every export archive of this owner. Used by every deletion path."""

    root = _owner_dir(owner_id)
    count = 0
    if root.is_dir():
        for directory in root.iterdir():
            if directory.is_dir():
                task = _TASKS.get(directory.name)
                if task is not None:
                    task.cancel()
                shutil.rmtree(directory, ignore_errors=True)
                count += 1
    remaining = [p for p in root.rglob("*") if p.is_file()] if root.is_dir() else []
    if remaining:
        raise ExportError(f"{len(remaining)} export file(s) could not be removed")
    return count


def delete_export(owner_id: int, export_id: str) -> None:
    directory = _export_dir(owner_id, export_id)
    task = _TASKS.get(export_id)
    if task is not None:
        task.cancel()
    if directory is not None:
        shutil.rmtree(directory, ignore_errors=True)


def sweep_expired(owner_id: int) -> None:
    list_exports(owner_id)  # normalizing removes expired archives


def start_export(owner_id: int) -> ExportStatus:
    """Begin an export, or return the one already running for this owner."""

    sweep_expired(owner_id)
    for existing in list_exports(owner_id):
        if existing.state in {"queued", "running"}:
            return existing
    export_id = uuid4().hex
    status = ExportStatus(export_id=export_id, owner_id=int(owner_id), state="queued", created_at=_now().isoformat())
    directory = _owner_dir(owner_id) / export_id
    _write_status(directory, status)
    task = asyncio.get_running_loop().create_task(_run_export(directory, status), name=f"export-{export_id}")
    _TASKS[export_id] = task
    task.add_done_callback(lambda _t, key=export_id: _TASKS.pop(key, None))
    return status


async def _run_export(directory: Path, status: ExportStatus) -> None:
    files_dir = directory / "files"
    tmp_zip = files_dir / "export.zip.partial"
    try:
        status.state = "running"
        _write_status(directory, status)
        files_dir.mkdir(parents=True, exist_ok=True)
        filename = f"longhouse-export-{_now().strftime('%Y%m%d-%H%M%S')}.zip"
        builder = _Builder(tmp_zip, status, directory)
        await builder.build()
        final = files_dir / filename
        os.replace(tmp_zip, final)
        status.state = "ready"
        status.filename = filename
        status.zip_bytes = final.stat().st_size
        status.finished_at = _now().isoformat()
        status.expires_at = (_now() + EXPORT_TTL).isoformat()
        _write_status(directory, status)
    except asyncio.CancelledError:
        shutil.rmtree(files_dir, ignore_errors=True)
        raise
    except Exception as exc:  # noqa: BLE001 - recorded on the status for the user
        logger.exception("export %s failed", status.export_id)
        shutil.rmtree(files_dir, ignore_errors=True)
        status.state = "failed"
        status.error = f"{type(exc).__name__}: {exc}"[:500]
        status.finished_at = _now().isoformat()
        _write_status(directory, status)


class _Builder:
    def __init__(self, path: Path, status: ExportStatus, directory: Path) -> None:
        self.path = path
        self.status = status
        self.directory = directory
        self.zf: zipfile.ZipFile | None = None
        self.counts = {
            "sessions": 0,
            "raw_objects": 0,
            "raw_records": 0,
            "media_files": 0,
            "inputs": 0,
            "input_attachments": 0,
            "archive_tables": 0,
            "archive_files": 0,
        }
        self.sessions: list[dict[str, Any]] = []

    async def _put(self, name: str, data: bytes) -> None:
        assert self.zf is not None
        await asyncio.to_thread(self.zf.writestr, name, data)
        self.status.files_written += 1
        self.status.bytes_written += len(data)

    async def build(self) -> None:
        catalog = get_catalogd_client()
        if catalog is None:
            raise ExportError("The session catalog is unavailable, so nothing could be exported.")
        owner = str(self.status.owner_id)
        session_ids = await self._owned_sessions(catalog, owner)
        self.status.sessions_total = len(session_ids)
        _write_status(self.directory, self.status)

        self.zf = zipfile.ZipFile(self.path, "w", compression=zipfile.ZIP_DEFLATED, allowZip64=True)
        try:
            for index, session_id in enumerate(session_ids):
                await self._export_session(catalog, owner, session_id)
                self.status.sessions_done = index + 1
                _write_status(self.directory, self.status)
            await self._export_archive()
            await self._put("README.txt", _README.encode("utf-8"))
            manifest = {
                "export_id": self.status.export_id,
                "created_at": self.status.created_at,
                "owner_id": self.status.owner_id,
                "counts": self.counts,
                "sessions": self.sessions,
            }
            await self._put("manifest.json", json.dumps(manifest, indent=2, default=str).encode("utf-8"))
        finally:
            await asyncio.to_thread(self.zf.close)

    async def _owned_sessions(self, catalog: Any, owner: str) -> list[str]:
        ids: list[str] = []
        after: str | None = None
        while True:
            page = await catalog.call(
                "storage.session.owned.list.v2",
                {"owner_id": owner, "after_session_id": after, "limit": _SESSION_PAGE},
                timeout_seconds=_RPC_TIMEOUT,
            )
            rows = page.get("sessions") or []
            for row in rows:
                if not row.get("deleted"):
                    ids.append(str(row["session_id"]))
            if not rows or page.get("has_more") is not True:
                return ids
            after = str(rows[-1]["session_id"])

    async def _export_session(self, catalog: Any, owner: str, session_id: str) -> None:
        prefix = f"sessions/{session_id}"
        after_key: str | None = None
        wrote_meta = False
        index_lines: list[str] = []
        ordinal = 0
        while True:
            manifest = await catalog.call(
                "storage.session.raw_manifest.v2",
                {"session_id": session_id, "owner_id": owner, "after_source_key": after_key, "limit": _RAW_PAGE},
                timeout_seconds=_RPC_TIMEOUT,
            )
            if manifest.get("found") is not True:
                return  # deleted or moved while we ran: not ours to export
            if not wrote_meta:
                await self._put(f"{prefix}/session.json", json.dumps(manifest.get("session"), indent=2, default=str).encode("utf-8"))
                wrote_meta = True
                self.counts["sessions"] += 1
                self.sessions.append({"session_id": session_id, "provider": (manifest.get("session") or {}).get("provider")})
            objects = manifest.get("objects") or []
            for item in objects:
                ordinal += 1
                decoded = await asyncio.to_thread(
                    read_raw_object_from_store,
                    FilesystemImmutableObjectStore(storage_v2_root(), tenant_id=str(item["tenant_id"])),
                    str(item["object_path"]),
                    expected_object_hash=str(item["object_hash"]),
                    expected_tenant_id=str(item["tenant_id"]),
                )
                body = bytearray()
                for record in decoded.spec.records:
                    body += record.data
                    if not record.data.endswith(b"\n"):
                        body += b"\n"
                name = f"{prefix}/raw/{ordinal:06d}-{item['envelope_id'][:16]}.jsonl"
                await self._put(name, bytes(body))
                self.counts["raw_objects"] += 1
                self.counts["raw_records"] += len(decoded.spec.records)
                index_lines.append(
                    json.dumps(
                        {
                            "file": name.rsplit("/", 1)[1],
                            "machine_id": item["machine_id"],
                            "provider": item["provider"],
                            "opaque_source_id": item["opaque_source_id"],
                            "source_epoch": item["source_epoch"],
                            "range_start": item["range_start"],
                            "range_end": item["range_end"],
                            "records": len(decoded.spec.records),
                        }
                    )
                )
            if not objects or manifest.get("objects_truncated") is not True:
                break
            last = objects[-1]
            after_key = json.dumps(
                [
                    last["machine_id"],
                    last["provider"],
                    last["opaque_source_id"],
                    last["source_epoch"],
                    f"{int(last['range_start']):020d}",
                    last["envelope_id"],
                ],
                separators=(",", ":"),
            )
        if index_lines:
            await self._put(f"{prefix}/raw/index.jsonl", ("\n".join(index_lines) + "\n").encode("utf-8"))
        await self._export_media(catalog, session_id, prefix)
        await self._export_inputs(catalog, owner, session_id, prefix)

    async def _export_inputs(self, catalog: Any, owner: str, session_id: str, prefix: str) -> None:
        """Messages sent to the session through Longhouse, and their images."""

        blob_root = attachment_blob_root().resolve()
        lines: list[str] = []
        after: list[str] | None = None
        while True:
            page = await catalog.call(
                "session.input.export.list.v2",
                {"owner_id": int(owner), "session_id": session_id, "after": after, "limit": _INPUT_PAGE},
                timeout_seconds=_RPC_TIMEOUT,
            )
            receipts = page.get("receipts") or []
            for receipt in receipts:
                attachments = []
                for attachment in receipt.get("attachments") or []:
                    blob = (blob_root / str(attachment.get("blob_path") or "")).resolve()
                    exported = None
                    if attachment.get("blob_path") and blob.is_relative_to(blob_root) and blob.is_file():
                        extension = _ATTACHMENT_EXTENSIONS.get(str(attachment.get("mime_type")), ".bin")
                        exported = f"inputs/{receipt['id']}/{attachment['id']}{extension}"
                        await self._put(f"{prefix}/{exported}", await asyncio.to_thread(blob.read_bytes))
                        self.counts["input_attachments"] += 1
                    attachments.append(
                        {key: attachment.get(key) for key in ("id", "mime_type", "byte_size", "sha256", "original_filename", "created_at")}
                        | {"file": exported}
                    )
                lines.append(
                    json.dumps(
                        {**{key: value for key, value in receipt.items() if key != "owner_id"}, "attachments": attachments}, default=str
                    )
                )
                self.counts["inputs"] += 1
            if not receipts or page.get("has_more") is not True:
                break
            after = [str(receipts[-1]["created_at"]), str(receipts[-1]["id"])]
        if lines:
            await self._put(f"{prefix}/inputs.jsonl", ("\n".join(lines) + "\n").encode("utf-8"))

    async def _export_media(self, catalog: Any, session_id: str, prefix: str) -> None:
        after_kind: str | None = None
        after_key: str | None = None
        tenant: str | None = None
        while True:
            page = await catalog.call(
                "storage.session.purge_manifest.v2",
                {"session_id": session_id, "after_kind": after_kind, "after_key": after_key, "limit": 200},
                timeout_seconds=_RPC_TIMEOUT,
            )
            tenant = str(page["tenant_id"]) if page.get("tenant_id") is not None else tenant
            rows = page.get("objects") or []
            for row in rows:
                if row.get("kind") != "media" or not row.get("object_path") or row.get("state") != "present":
                    continue
                data = await asyncio.to_thread(
                    FilesystemImmutableObjectStore(storage_v2_root(), tenant_id=tenant).read_verified,
                    tenant_id=tenant,
                    key=str(row["object_path"]),
                    sha256=str(row["object_hash"]),
                    max_bytes=_MAX_MEDIA_BYTES,
                )
                await self._put(f"{prefix}/media/{row['key']}.bin", data)
                self.counts["media_files"] += 1
            if not rows or page.get("has_more") is not True:
                return
            after_kind, after_key = str(rows[-1]["kind"]), str(rows[-1]["key"])

    async def _export_archive(self) -> None:
        """The older archive store, when it holds anything."""

        zf = self.zf
        assert zf is not None

        def dump() -> tuple[int, int]:
            """Stream each table into the zip row by row; the archive can be gigabytes."""

            tables_written = 0
            bytes_written = 0
            factory = archive_database_factory()
            if factory is None:
                return 0, 0
            with factory() as db:
                tables = [AgentSession.__table__] + [table for table, _cols in reversed(_session_tables())]
                for table in tables:
                    handle = None
                    try:
                        result = db.execute(select(table).execution_options(yield_per=_ROW_BATCH)).mappings()
                        for row in result:
                            if handle is None:
                                handle = zf.open(f"archive/tables/{table.name}.jsonl", "w", force_zip64=True)
                                tables_written += 1
                            line = (json.dumps({key: _jsonable(value) for key, value in row.items()}, default=str) + "\n").encode("utf-8")
                            handle.write(line)
                            bytes_written += len(line)
                    finally:
                        if handle is not None:
                            handle.close()
            return tables_written, bytes_written

        tables_written, bytes_written = await asyncio.to_thread(dump)
        self.counts["archive_tables"] += tables_written
        self.status.files_written += tables_written
        self.status.bytes_written += bytes_written

        archive_root = Path(get_settings().archive_root)
        for chunk in sorted((archive_root / "tenants").glob("*/sessions/*/chunks/*")) if (archive_root / "tenants").is_dir() else []:
            if chunk.is_file():
                await asyncio.to_thread(self.zf.write, chunk, f"archive/chunks/{chunk.relative_to(archive_root / 'tenants').as_posix()}")
                self.status.files_written += 1
                self.counts["archive_files"] += 1

        def media_rows() -> list[tuple[str, Path]]:
            factory = archive_database_factory()
            if factory is None:
                return []
            with factory() as db:
                return [(row.sha256, absolute_media_path(row)) for row in db.execute(select(MediaObject)).scalars()]

        for sha, path in await asyncio.to_thread(media_rows):
            if path.is_file():
                await asyncio.to_thread(self.zf.write, path, f"archive/media/{sha}.bin")
                self.status.files_written += 1
                self.counts["archive_files"] += 1


def _jsonable(value: Any) -> Any:
    if isinstance(value, bytes):
        return {"base64": base64.b64encode(value).decode("ascii")}
    if isinstance(value, datetime):
        return value.isoformat()
    return value


_README = """Longhouse data export

sessions/<session id>/session.json   what Longhouse knows about the session
sessions/<session id>/raw/*.jsonl    the provider transcript, one provider line per line
sessions/<session id>/raw/index.jsonl  which machine and source each raw file came from
sessions/<session id>/media/         images from the session
sessions/<session id>/inputs.jsonl   messages you sent to the session from the web, phone or another session
sessions/<session id>/inputs/        images attached to those messages, while they are still kept
archive/                             the older archive store (tables as JSONL, chunk files, media), if you have any
manifest.json                        counts and the session list

This file is a full copy of your transcripts. Keep it somewhere you trust.
"""

__all__ = [
    "EXPORT_TTL",
    "ExportError",
    "ExportStatus",
    "delete_all_exports",
    "delete_export",
    "export_file",
    "get_export",
    "list_exports",
    "start_export",
]
