"""Test helper: seed an archive tier (database rows, chunk files, media, attachments)."""

from __future__ import annotations

import hashlib
from dataclasses import dataclass
from datetime import UTC
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

from sqlalchemy.orm import Session
from zerg.database import Base
from zerg.database import make_engine
from zerg.database import make_sessionmaker
from zerg.models.agents import AgentEvent
from zerg.models.agents import AgentSession
from zerg.models.agents import AgentSourceLine
from zerg.models.agents import ArchiveChunk
from zerg.models.agents import MediaObject
from zerg.models.agents import SessionMediaRef
from zerg.services.archive_store import ArchiveRecord
from zerg.services.archive_store import FilesystemArchiveStore
from zerg.services.media_store import media_storage_relative_path


@dataclass
class ArchiveTier:
    factory: object
    archive_root: Path
    media_root: Path
    attachment_root: Path

    def seed_session(self, session_id: UUID, *, media_payload: bytes | None = None, tenant: str = "tenant-a") -> dict[str, Path]:
        """One legacy session: row, event, source line, sealed chunk, media blob, attachment blob."""
        now = datetime.now(UTC)
        files: dict[str, Path] = {}
        store = FilesystemArchiveStore(self.archive_root)
        chunk = store.write_chunk(
            [
                ArchiveRecord(
                    tenant_id=tenant,
                    session_id=str(session_id),
                    stream="source_lines",
                    source_seq=1,
                    raw_bytes=b'{"legacy":"secret transcript"}',
                )
            ]
        )
        files["chunk"] = chunk.path
        with self.factory() as db:  # type: Session
            db.add(AgentSession(id=session_id, provider="codex", environment="production", started_at=now))
            db.flush()
            db.add(AgentEvent(session_id=session_id, role="user", content_text="legacy secret text", timestamp=now))
            db.add(
                AgentSourceLine(
                    session_id=session_id,
                    source_path="/x/y.jsonl",
                    source_offset=0,
                    branch_id=1,
                    raw_json='{"legacy":"secret transcript"}',
                    line_hash=hashlib.sha256(str(session_id).encode()).hexdigest(),
                )
            )
            db.add(
                ArchiveChunk(
                    tenant_id=tenant,
                    session_id=session_id,
                    stream="source_lines",
                    relative_path=chunk.relative_path,
                    first_source_seq=1,
                    last_source_seq=1,
                    record_count=1,
                    uncompressed_bytes=chunk.uncompressed_bytes,
                    compressed_bytes=chunk.compressed_bytes,
                    payload_sha256=chunk.payload_sha256,
                    file_sha256=chunk.file_sha256,
                )
            )
            if media_payload is not None:
                digest = hashlib.sha256(media_payload).hexdigest()
                relative = media_storage_relative_path(digest)
                blob = self.media_root / relative
                blob.parent.mkdir(parents=True, exist_ok=True)
                blob.write_bytes(media_payload)
                files["media"] = blob
                if db.get(MediaObject, digest) is None:
                    db.add(
                        MediaObject(
                            sha256=digest,
                            mime_type="image/png",
                            byte_size=len(media_payload),
                            storage_path=str(relative),
                            first_seen_session_id=session_id,
                        )
                    )
                    db.flush()
                db.add(
                    SessionMediaRef(
                        session_id=session_id,
                        original_kind="image",
                        media_sha256=digest,
                        media_state="present",
                        source_path="/x/y.jsonl",
                        source_offset=0,
                    )
                )
            db.commit()
        attach = self.attachment_root / str(session_id) / f"{uuid4()}.bin"
        attach.parent.mkdir(parents=True, exist_ok=True)
        attach.write_bytes(b"attachment bytes")
        files["attachment"] = attach
        return files

    def counts(self) -> dict[str, int]:
        with self.factory() as db:
            return {
                "sessions": db.query(AgentSession).count(),
                "events": db.query(AgentEvent).count(),
                "source_lines": db.query(AgentSourceLine).count(),
                "archive_chunks": db.query(ArchiveChunk).count(),
                "media_objects": db.query(MediaObject).count(),
                "media_refs": db.query(SessionMediaRef).count(),
            }


def make_archive_tier(tmp_path: Path, monkeypatch) -> ArchiveTier:
    tmp_path.mkdir(parents=True, exist_ok=True)
    engine = make_engine(f"sqlite:///{tmp_path}/archive.db")
    Base.metadata.create_all(bind=engine)
    factory = make_sessionmaker(engine)
    archive_root = tmp_path / "archive"
    media_root = tmp_path / "media"
    attachment_root = tmp_path / "attachments"
    for path in (archive_root, media_root, attachment_root):
        path.mkdir()
    monkeypatch.setenv("LONGHOUSE_MEDIA_BLOB_ROOT", str(media_root))
    monkeypatch.setenv("LONGHOUSE_ATTACHMENT_BLOB_ROOT", str(attachment_root))
    monkeypatch.setattr("zerg.services.archive_purge.get_session_factory", lambda: factory)
    monkeypatch.setattr("zerg.services.archive_purge.get_settings", lambda: SimpleNamespace(archive_root=str(archive_root)))
    monkeypatch.setattr("zerg.services.data_export.get_session_factory", lambda: factory)
    monkeypatch.setattr("zerg.services.data_export.get_settings", lambda: SimpleNamespace(archive_root=str(archive_root)))
    monkeypatch.setattr("zerg.database.get_session_factory", lambda: factory)
    return ArchiveTier(factory, archive_root, media_root, attachment_root)
