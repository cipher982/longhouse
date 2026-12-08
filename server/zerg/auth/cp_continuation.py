"""Keep signed-in hosted sessions working while the control plane is unreachable.

A hosted tenant verifies control-plane (CP) access tokens that live ten
minutes, and only the CP can refresh them. Without this module a CP outage
signs every browser and phone out of every tenant about ten minutes after it
starts, even though the tenant itself is healthy.

The tenant already sees every refresh and sign-in: it relays them to the CP and
hands the result to the client. For each session (CP ``sid``) it records the
current refresh token's hash, the access token it handed out, and when the CP
last vouched for the session. When a later refresh cannot reach the CP (network
error or 5xx, never a 4xx), the CP has failed that way without a single good
answer for at least ``OUTAGE_GRACE_SECONDS``, and the client presents exactly
that current refresh token, the tenant grants the session's last access token
another ``GRANT_SECONDS`` past its ``exp``. The verifier (``zerg.auth.strategy``) accepts
an expired CP token only when it is that session's recorded token and its grant
is live.

Limits, so revocation weakens only as far as an outage forces it to:
- Only a sustained CP outage starts a grant. One 5xx or timeout does not: the
  CP must keep failing for ``OUTAGE_GRACE_SECONDS``, and any good CP answer, or
  a quiet gap longer than ``OUTAGE_GAP_SECONDS``, starts the count again. A CP
  answer of 4xx (revoked, expired, reuse) forgets the session at once.
- A grant never outlives ``CONTINUATION_SECONDS`` after the CP last vouched for
  the session, nor the CP refresh token's own expiry.
- Only the latest access token of a session can be extended, never an older one
  and never one from a different session.
- Logout on the tenant forgets the session locally even when the CP is down.
- When the CP answers again, the next refresh goes to it as usual and the
  ordinary rotation replaces the record.

State is one small JSON file in the tenant data directory (a tenant has one
owner and a handful of devices), so it survives a tenant restart during an
outage. Writes are atomic and serialized with a file lock. The file holds no
usable credential: the refresh token only as a hash, and the access token
sealed under a key derived from the refresh token, so only a client presenting
that refresh token can get it back.
"""

from __future__ import annotations

import base64
import fcntl
import hashlib
import json
import logging
import os
import time
from contextlib import contextmanager
from pathlib import Path
from typing import Any
from typing import Iterator

from cryptography.exceptions import InvalidTag
from cryptography.hazmat.primitives.ciphers.aead import AESGCM

logger = logging.getLogger(__name__)

# How long a session may run on the tenant's word alone after the CP last
# vouched for it. One working day covers a control-plane host loss and its
# restore from backup (docs: control-plane/docs/specs/hosted-identity.md).
CONTINUATION_SECONDS = 24 * 60 * 60
# Each outage refresh extends the session by one access-token lifetime, so a
# client that stops refreshing (logged out, closed) stops being accepted soon.
GRANT_SECONDS = 10 * 60
# A grant needs the CP to have been failing this long with no good answer in
# between, so one bad gateway or timeout never opens the revocation gap.
OUTAGE_GRACE_SECONDS = 3 * 60
# Failures further apart than this are separate blips, not one outage. Longer
# than a grant, so a granted client refreshing on schedule keeps it going.
OUTAGE_GAP_SECONDS = GRANT_SECONDS + 5 * 60
STATE_FILENAME = "cp-session-continuation.json"
MAX_SESSIONS = 64


def _state_path() -> Path:
    from zerg.config import get_settings

    return Path(get_settings().data_dir) / STATE_FILENAME


def _hash(token: str) -> str:
    return hashlib.sha256(token.encode("utf-8")).hexdigest()


def _seal_key(refresh_token: str) -> bytes:
    # Domain-separated from ``_hash`` so the stored hash does not give the key.
    return hashlib.sha256(b"longhouse-cp-continuation-seal-v1\0" + refresh_token.encode("utf-8")).digest()


def _seal(runtime_token: str, *, refresh_token: str, session_id: str) -> str:
    nonce = os.urandom(12)
    sealed = AESGCM(_seal_key(refresh_token)).encrypt(nonce, runtime_token.encode("utf-8"), session_id.encode("utf-8"))
    return base64.b64encode(nonce + sealed).decode("ascii")


def _unseal(sealed: Any, *, refresh_token: str, session_id: str) -> str | None:
    try:
        raw = base64.b64decode(str(sealed))
        plain = AESGCM(_seal_key(refresh_token)).decrypt(raw[:12], raw[12:], session_id.encode("utf-8"))
        return plain.decode("utf-8")
    except (InvalidTag, ValueError, TypeError):
        return None


@contextmanager
def _locked_state(write: bool) -> Iterator[dict[str, Any]]:
    path = _state_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    lock_path = path.with_suffix(".lock")
    with open(lock_path, "a+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX if write else fcntl.LOCK_SH)
        try:
            try:
                state = json.loads(path.read_text())
                if not isinstance(state, dict):
                    state = {}
            except (OSError, ValueError):
                state = {}
            sessions = state.setdefault("sessions", {})
            if not isinstance(sessions, dict):
                state["sessions"] = {}
            yield state
            if write:
                tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
                fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                with os.fdopen(fd, "w") as handle:
                    json.dump(state, handle, sort_keys=True)
                os.replace(tmp, path)
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)


def remember(
    *,
    refresh_token: str,
    runtime_token: str,
    session_id: str,
    token_id: str,
    cp_user_id: int,
    refresh_expires_at: Any = None,
    now: float | None = None,
) -> None:
    """Record what the CP just vouched for. Never raises."""
    now = time.time() if now is None else now
    try:
        with _locked_state(write=True) as state:
            # The CP just answered, so any outage being counted is over.
            state.pop("outage", None)
            sessions = state["sessions"]
            sessions[session_id] = {
                "refresh_hash": _hash(refresh_token),
                "runtime_token_sealed": _seal(runtime_token, refresh_token=refresh_token, session_id=session_id),
                "token_id": token_id,
                "cp_user_id": int(cp_user_id),
                "vouched_at": now,
                "refresh_expires_at": _epoch(refresh_expires_at),
                "grant_until": None,
            }
            # Drop the oldest sessions past the cap; they were vouched for longest ago.
            if len(sessions) > MAX_SESSIONS:
                for sid, _ in sorted(sessions.items(), key=lambda kv: kv[1].get("vouched_at") or 0)[: len(sessions) - MAX_SESSIONS]:
                    sessions.pop(sid, None)
    except Exception:  # noqa: BLE001 - continuation is a fallback; never break a sign-in
        logger.warning("cp_continuation_remember_failed", exc_info=True)


def forget(*, refresh_token: str | None = None, session_id: str | None = None, cp_answered: bool = False) -> None:
    """Drop a session (logout, or the CP rejected its refresh). Never raises.

    ``cp_answered`` means the CP itself said no, which also ends any outage
    being counted.
    """
    if not refresh_token and not session_id:
        return
    try:
        with _locked_state(write=True) as state:
            if cp_answered:
                state.pop("outage", None)
            sessions = state["sessions"]
            if session_id:
                sessions.pop(session_id, None)
            if refresh_token:
                digest = _hash(refresh_token)
                for sid in [sid for sid, entry in sessions.items() if entry.get("refresh_hash") == digest]:
                    sessions.pop(sid, None)
    except Exception:  # noqa: BLE001
        logger.warning("cp_continuation_forget_failed", exc_info=True)


def _note_outage(state: dict[str, Any], now: float) -> float:
    """Record one more CP failure; return how long the current outage has lasted."""
    outage = state.get("outage")
    if not isinstance(outage, dict) or now - float(outage.get("last_failure_at") or 0) > OUTAGE_GAP_SECONDS:
        outage = {"since": now}
    outage["last_failure_at"] = now
    state["outage"] = outage
    return now - float(outage.get("since") or now)


def continue_session(refresh_token: str, *, now: float | None = None) -> dict | None:
    """Grant the session behind ``refresh_token`` one more access lifetime while the CP is down.

    Called once per refresh the CP failed to answer. Returns a refresh payload
    shaped like the CP's (same access and refresh token, ``expires_in`` up to
    the grant) or None when the outage is not yet sustained, or this token is
    not the current one of a session the CP vouched for recently enough.
    """
    now = time.time() if now is None else now
    digest = _hash(refresh_token)
    try:
        with _locked_state(write=True) as state:
            outage_age = _note_outage(state, now)
            if outage_age < OUTAGE_GRACE_SECONDS:
                logger.warning("cp_continuation_refused reason=outage_not_sustained outage_age_s=%d", outage_age)
                return None
            for sid, entry in state["sessions"].items():
                if entry.get("refresh_hash") != digest:
                    continue
                limit = float(entry.get("vouched_at") or 0) + CONTINUATION_SECONDS
                refresh_expires = entry.get("refresh_expires_at")
                if refresh_expires:
                    limit = min(limit, float(refresh_expires))
                grant_until = min(now + GRANT_SECONDS, limit)
                if grant_until <= now:
                    logger.warning("cp_continuation_refused reason=window_spent sid=%s", sid)
                    return None
                runtime_token = _unseal(entry.get("runtime_token_sealed"), refresh_token=refresh_token, session_id=sid)
                if runtime_token is None:
                    logger.warning("cp_continuation_refused reason=unsealable sid=%s", sid)
                    return None
                entry["grant_until"] = grant_until
                logger.warning(
                    "cp_continuation_granted sid=%s until=%d vouched_age_s=%d",
                    sid,
                    grant_until,
                    now - float(entry.get("vouched_at") or 0),
                )
                payload = {
                    "runtime_token": runtime_token,
                    "expires_in": max(1, int(grant_until - now)),
                    "refresh_token": refresh_token,
                    "device_session_id": sid,
                    "continued_without_control_plane": True,
                }
                if refresh_expires:
                    payload["refresh_token_expires_at"] = _iso(refresh_expires)
                return payload
    except Exception:  # noqa: BLE001
        logger.warning("cp_continuation_lookup_failed", exc_info=True)
    return None


def grant_allows(*, session_id: str, token_id: str, cp_user_id: int, now: float | None = None) -> bool:
    """True when an expired CP access token is the live outage grant of its session."""
    now = time.time() if now is None else now
    try:
        with _locked_state(write=False) as state:
            entry = state["sessions"].get(session_id)
    except Exception:  # noqa: BLE001
        logger.warning("cp_continuation_read_failed", exc_info=True)
        return False
    if not entry or entry.get("token_id") != token_id or int(entry.get("cp_user_id") or -1) != int(cp_user_id):
        return False
    grant_until = entry.get("grant_until")
    return bool(grant_until) and float(grant_until) > now


def _epoch(value: Any) -> float | None:
    if value is None or value == "":
        return None
    if isinstance(value, (int, float)):
        return float(value)
    from datetime import datetime
    from datetime import timezone

    try:
        parsed = datetime.fromisoformat(str(value).replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed.timestamp()


def _iso(epoch: float) -> str:
    from datetime import datetime
    from datetime import timezone

    return datetime.fromtimestamp(float(epoch), tz=timezone.utc).isoformat().replace("+00:00", "Z")
