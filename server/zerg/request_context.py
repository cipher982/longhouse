"""One request id per action, carried in a contextvar and stamped on every log record.

The id travels in the ``X-Longhouse-Request-Id`` header (engine -> API) and in the
catalogd RPC envelope (API -> catalogd). It is a UUIDv7 so ids sort by time and
can become the trace id later. Dependency-free: logging_config imports this.
"""

from __future__ import annotations

import os
import re
import secrets
import time
import uuid
from contextvars import ContextVar
from contextvars import Token
from typing import TypeGuard

REQUEST_ID_HEADER = "X-Longhouse-Request-Id"

# Safe charset and bounded length: the value is echoed in a response header and
# written into logs, so anything outside this is replaced, never passed along.
_VALID_REQUEST_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{7,63}\Z")

_request_id: ContextVar[str | None] = ContextVar("longhouse_request_id", default=None)


def new_request_id() -> str:
    """A UUIDv7 (48-bit unix ms, 74 random bits), canonical hyphenated form."""

    value = (int(time.time() * 1000) & ((1 << 48) - 1)) << 80
    value |= 0x7 << 76
    value |= secrets.randbits(12) << 64
    value |= 0b10 << 62
    value |= secrets.randbits(62)
    return str(uuid.UUID(int=value))


def is_valid_request_id(value: object) -> TypeGuard[str]:
    return isinstance(value, str) and _VALID_REQUEST_ID.fullmatch(value) is not None


def accept_or_mint(candidate: object) -> str:
    return candidate if is_valid_request_id(candidate) else new_request_id()


def current_request_id() -> str | None:
    return _request_id.get()


def set_request_id(value: str | None) -> Token[str | None]:
    return _request_id.set(value)


def reset_request_id(token: Token[str | None]) -> None:
    _request_id.reset(token)


_static_fields: dict[str, str] | None = None


def _tenant() -> str | None:
    return os.getenv("LONGHOUSE_TENANT_ID") or os.getenv("INSTANCE_ID") or None


def _build_commit() -> str | None:
    try:
        from zerg.build_info import load

        return load().commit_short
    except Exception:
        return None


def static_log_fields() -> dict[str, str]:
    """Per-process fields (tenant, build_commit), computed once."""

    global _static_fields
    if _static_fields is None:
        fields = {"tenant": _tenant(), "build_commit": _build_commit()}
        _static_fields = {key: value for key, value in fields.items() if value}
    return _static_fields


def _runtime_epoch() -> str | None:
    """The server process's epoch; absent in daemons that never load admission."""

    import sys

    module = sys.modules.get("zerg.services.runtime_admission")
    admission = getattr(module, "_RUNTIME_ADMISSION", None) if module else None
    return getattr(admission, "runtime_epoch", None)


def ambient_log_fields() -> dict[str, str]:
    fields = dict(static_log_fields())
    epoch = _runtime_epoch()
    if epoch:
        fields["runtime_epoch"] = epoch
    request_id = _request_id.get()
    if request_id:
        fields["request_id"] = request_id
    return fields
