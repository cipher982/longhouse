"""Cached compressed native-state snapshots for cross-device continuation.

Providers like Antigravity store authoritative conversation history in a local
SQLite database (``~/.gemini/antigravity-cli/conversations/<id>.db``) rather
than a resumable JSONL transcript. When a user continues an Antigravity session
on another machine, the origin Machine Agent exports a read-only WAL-safe copy,
zstd-compresses it, and uploads it here so the target Machine Agent can
download, decompress, re-key to a fresh conversation UUID, and resume natively
with full history intact.

One snapshot per ``(owner_id, session_id, provider)`` is retained on disk
under ``data_dir/continuation-state`` (overwritten atomically on re-export) so
a later cross-device continuation still succeeds even if the origin machine is
offline, while staying bounded under ``NATIVE_STATE_CACHE_BUDGET_BYTES``.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import logging
import os
import re
import secrets
import shutil
from collections.abc import AsyncIterator
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from typing import Any
from uuid import UUID

from zerg.config import get_settings

logger = logging.getLogger(__name__)

SUPPORTED_NATIVE_STATE_PROVIDERS = frozenset({"antigravity"})
# 96 MiB compressed covers ~433 MiB raw SQLite DBs (~4x zstd compression).
MAX_NATIVE_STATE_COMPRESSED_BYTES = 96 * 1024 * 1024
# Total per-owner on-disk budget before oldest cached snapshots are pruned.
NATIVE_STATE_CACHE_BUDGET_BYTES = 2 * 1024 * 1024 * 1024
ZSTD_MAGIC = b"\x28\xb5\x2f\xfd"
_SHA256_RE = re.compile(r"^[0-9a-f]{64}$")


class NativeStateError(ValueError):
    """Base error for continuation native-state storage."""


class NativeStateValidationError(NativeStateError):
    """Raised when headers or payload fail validation."""


class NativeStateTooLargeError(NativeStateError):
    """Raised when an uploaded snapshot exceeds MAX_NATIVE_STATE_COMPRESSED_BYTES."""


def native_state_root() -> Path:
    override = os.getenv("LONGHOUSE_CONTINUATION_STATE_ROOT")
    if override:
        return Path(override).expanduser()
    return get_settings().data_dir / "continuation-state"


def _normalize_provider(provider: str) -> str:
    cleaned = str(provider or "").strip().lower()
    if cleaned not in SUPPORTED_NATIVE_STATE_PROVIDERS:
        raise NativeStateValidationError(f"Unsupported native-state provider: {cleaned or '<empty>'}")
    return cleaned


def _session_dir(owner_id: int, session_id: UUID) -> Path:
    return native_state_root() / str(int(owner_id)) / str(session_id)


def _blob_path(owner_id: int, session_id: UUID, provider: str) -> Path:
    return _session_dir(owner_id, session_id) / f"{provider}.db.zst"


def _meta_path(owner_id: int, session_id: UUID, provider: str) -> Path:
    return _session_dir(owner_id, session_id) / f"{provider}.meta.json"


def _ensure_private_dir(path: Path) -> None:
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    try:
        os.chmod(path, 0o700)
    except OSError:
        pass


def _open_temp_private(directory: Path, prefix: str) -> tuple[Path, int]:
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    for _ in range(8):
        candidate = directory / f".{prefix}.{secrets.token_hex(8)}.tmp"
        try:
            fd = os.open(candidate, flags, 0o600)
            return candidate, fd
        except FileExistsError:
            continue
    raise OSError(f"Failed to allocate temp file in {directory}")


def _write_json_atomic(path: Path, payload: dict[str, Any]) -> None:
    tmp_path, fd = _open_temp_private(path.parent, path.name)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(json.dumps(payload, separators=(",", ":"), sort_keys=True).encode("utf-8"))
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def read_native_state_snapshot(
    *,
    owner_id: int,
    session_id: UUID,
    provider: str = "antigravity",
) -> tuple[Path, dict[str, Any]] | None:
    try:
        normalized = _normalize_provider(provider)
    except NativeStateValidationError:
        return None
    blob = _blob_path(owner_id, session_id, normalized)
    meta_file = _meta_path(owner_id, session_id, normalized)
    if not blob.is_file() or not meta_file.is_file():
        return None
    try:
        meta = json.loads(meta_file.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(meta, dict):
        return None
    if str(meta.get("provider") or "").strip().lower() != normalized:
        return None
    return blob, meta


def has_native_state_snapshot(
    *,
    owner_id: int,
    session_id: UUID,
    provider: str = "antigravity",
) -> bool:
    return read_native_state_snapshot(owner_id=owner_id, session_id=session_id, provider=provider) is not None


def is_native_state_snapshot_fresh(
    meta: dict[str, Any],
    *,
    parent_last_activity_at: datetime | None,
    tolerance_secs: int = 5,
) -> bool:
    """Whether a cached native-state snapshot is at least as fresh as the parent session.

    When the origin machine is offline or export fails, serving a snapshot from
    before the user's latest turns would silently drop recent conversation
    history. Falling back to a handoff brief built from Longhouse's stored
    events is strictly safer than rewinding the model.
    """
    if parent_last_activity_at is None:
        return True
    raw_exported = meta.get("exported_at")
    if not isinstance(raw_exported, str) or not raw_exported.strip():
        return False
    try:
        exported_at = datetime.fromisoformat(raw_exported.strip().replace("Z", "+00:00"))
    except ValueError:
        return False
    if exported_at.tzinfo is None:
        exported_at = exported_at.replace(tzinfo=timezone.utc)
    activity_utc = (
        parent_last_activity_at.replace(tzinfo=timezone.utc)
        if parent_last_activity_at.tzinfo is None
        else parent_last_activity_at.astimezone(timezone.utc)
    )
    return exported_at + timedelta(seconds=tolerance_secs) >= activity_utc


def delete_session_native_state(*, owner_id: int, session_id: UUID | str) -> int:
    """Remove any cached native-state snapshots for one session; returns bytes freed."""
    try:
        sid = session_id if isinstance(session_id, UUID) else UUID(str(session_id))
    except ValueError:
        return 0
    session_dir = _session_dir(owner_id, sid)
    if not session_dir.exists():
        return 0
    freed = 0
    try:
        for item in session_dir.iterdir():
            try:
                freed += item.stat().st_size
            except OSError:
                pass
        shutil.rmtree(session_dir, ignore_errors=True)
    except OSError:
        return freed
    return freed


def delete_owner_native_state(*, owner_id: int) -> int:
    """Remove the entire cached native-state directory for an owner; returns bytes freed."""
    owner_dir = native_state_root() / str(int(owner_id))
    if not owner_dir.exists():
        return 0
    freed = 0
    try:
        for root, _, files in os.walk(owner_dir):
            for fname in files:
                try:
                    freed += (Path(root) / fname).stat().st_size
                except OSError:
                    pass
        shutil.rmtree(owner_dir, ignore_errors=True)
    except OSError:
        return freed
    return freed


def _prune_owner_cache(owner_dir: Path, *, keep_session_dir: Path, budget_bytes: int = NATIVE_STATE_CACHE_BUDGET_BYTES) -> None:
    if not owner_dir.is_dir():
        return
    entries: list[tuple[float, int, Path]] = []
    total_bytes = 0
    try:
        for session_dir in owner_dir.iterdir():
            if not session_dir.is_dir():
                continue
            blobs = list(session_dir.glob("*.db.zst"))
            if not blobs:
                continue
            size = 0
            mtime = 0.0
            has_inflight_tmp = False
            for item in session_dir.iterdir():
                if item.name.endswith(".tmp"):
                    has_inflight_tmp = True
                    continue
                try:
                    stat = item.stat()
                except OSError:
                    continue
                size += stat.st_size
                mtime = max(mtime, stat.st_mtime)
            total_bytes += size
            if not has_inflight_tmp:
                entries.append((mtime, size, session_dir))
    except OSError:
        return
    if total_bytes <= budget_bytes:
        return
    entries.sort(key=lambda item: item[0])
    keep_resolved = keep_session_dir.resolve()
    for _, size, session_dir in entries:
        if total_bytes <= budget_bytes:
            break
        try:
            if session_dir.resolve() == keep_resolved:
                continue
            for item in session_dir.iterdir():
                if item.name.endswith(".tmp"):
                    continue
                item.unlink(missing_ok=True)
            session_dir.rmdir()
            total_bytes -= size
        except OSError:
            continue


async def store_native_state_stream(
    *,
    owner_id: int,
    session_id: UUID,
    provider: str,
    provider_thread_id: str,
    expected_sha256: str,
    chunks: AsyncIterator[bytes],
    origin_device_id: str | None = None,
) -> dict[str, Any]:
    normalized = _normalize_provider(provider)
    thread_clean = str(provider_thread_id or "").strip()
    try:
        thread_clean = str(UUID(thread_clean))
    except ValueError as exc:
        raise NativeStateValidationError("provider_thread_id must be a valid UUID") from exc

    sha_expected = str(expected_sha256 or "").strip().lower()
    if not _SHA256_RE.match(sha_expected):
        raise NativeStateValidationError("X-Longhouse-State-Sha256 must be a 64-character hex SHA-256 digest")

    session_dir = _session_dir(owner_id, session_id)
    _ensure_private_dir(session_dir)
    blob_dest = _blob_path(owner_id, session_id, normalized)
    meta_dest = _meta_path(owner_id, session_id, normalized)

    tmp_path, fd = _open_temp_private(session_dir, f"{normalized}.db.zst")
    hasher = hashlib.sha256()
    total_bytes = 0
    prefix = bytearray()
    try:
        with os.fdopen(fd, "wb") as handle:
            async for chunk in chunks:
                if not chunk:
                    continue
                total_bytes += len(chunk)
                if total_bytes > MAX_NATIVE_STATE_COMPRESSED_BYTES:
                    raise NativeStateTooLargeError(f"Native state upload exceeds {MAX_NATIVE_STATE_COMPRESSED_BYTES} bytes")
                if len(prefix) < len(ZSTD_MAGIC):
                    need = len(ZSTD_MAGIC) - len(prefix)
                    prefix.extend(chunk[:need])
                hasher.update(chunk)
                handle.write(chunk)
            handle.flush()
            os.fsync(handle.fileno())

        if total_bytes == 0:
            raise NativeStateValidationError("Native state upload body is empty")
        if bytes(prefix) != ZSTD_MAGIC:
            raise NativeStateValidationError("Native state upload must be a zstd-compressed archive")
        actual_sha = hasher.hexdigest()
        if actual_sha != sha_expected:
            raise NativeStateValidationError("Native state SHA-256 mismatch")

        os.replace(tmp_path, blob_dest)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise

    meta = {
        "session_id": str(session_id),
        "provider": normalized,
        "provider_thread_id": thread_clean,
        "sha256": actual_sha,
        "compressed_bytes": total_bytes,
        "origin_device_id": str(origin_device_id).strip() if origin_device_id else None,
        "exported_at": datetime.now(timezone.utc).isoformat(),
    }
    _write_json_atomic(meta_dest, meta)
    await asyncio.to_thread(_prune_owner_cache, session_dir.parent, keep_session_dir=session_dir)
    return meta
