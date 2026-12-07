"""A read-only credential for one route: ``GET /api/agents/machines/summary``.

Release automation (the promote-machine-release workflow) needs to read which
Machine Agent versions are healthy on the maintainer's tenant. A device token
could do that, but it carries the owner's full machine authority, including
steering sessions, so it must not sit in a CI secret store. This token cannot
act: ``verify_agents_token`` admits it on exactly one method and path and
refuses it everywhere else.

It is stateless. The token is ``zms_<payload>.<mac>``: a JSON payload (owner,
audience, expiry) and an HMAC-SHA256 over it, keyed from this tenant's
``INTERNAL_API_SECRET`` with a purpose label. The key is therefore per tenant,
and rotating that secret revokes every token. It is minted only by the
tenant's internal route, which the control plane (or an operator holding the
derived tenant secret) calls with ``X-Internal-Token``. It is not a device
token, a managed-session token or a browser JWT, so no other auth path
recognises it.
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import time
from dataclasses import dataclass

from zerg.auth.managed_session_tokens import _managed_session_audience
from zerg.config import get_settings

MACHINE_SUMMARY_TOKEN_PREFIX = "zms_"
MACHINE_SUMMARY_SCOPE = "machine_summary:read"
MACHINE_SUMMARY_TOKEN_LIFETIME_SECONDS = 180 * 24 * 3600
# The one request this credential may make.
MACHINE_SUMMARY_ALLOWED_ROUTE = ("GET", "/agents/machines/summary")
_KEY_PURPOSE = b"longhouse/machine-summary-token/v1"


@dataclass(frozen=True)
class MachineSummaryToken:
    owner_id: int
    scope: str
    expires_at: int


def _key() -> bytes | None:
    secret = str(get_settings().internal_api_secret or "")
    if not secret:
        return None
    return hmac.new(secret.encode("utf-8"), _KEY_PURPOSE, hashlib.sha256).digest()


def _b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def _unb64(text: str) -> bytes:
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


def issue_machine_summary_token(*, owner_id: int, lifetime_seconds: int = MACHINE_SUMMARY_TOKEN_LIFETIME_SECONDS) -> tuple[str, int]:
    """Return ``(token, expires_at_epoch)``."""

    key = _key()
    if key is None:
        raise RuntimeError("INTERNAL_API_SECRET is not configured")
    expires_at = int(time.time()) + int(lifetime_seconds)
    payload = _b64(
        json.dumps(
            {"sub": int(owner_id), "scp": MACHINE_SUMMARY_SCOPE, "aud": _managed_session_audience(), "exp": expires_at},
            separators=(",", ":"),
        ).encode()
    )
    mac = _b64(hmac.new(key, payload.encode("ascii"), hashlib.sha256).digest())
    return f"{MACHINE_SUMMARY_TOKEN_PREFIX}{payload}.{mac}", expires_at


def validate_machine_summary_token(token: str) -> MachineSummaryToken | None:
    raw = str(token or "").strip()
    if not raw.startswith(MACHINE_SUMMARY_TOKEN_PREFIX):
        return None
    payload, _, mac = raw[len(MACHINE_SUMMARY_TOKEN_PREFIX) :].partition(".")
    key = _key()
    if key is None or not payload or not mac:
        return None
    expected = _b64(hmac.new(key, payload.encode("ascii", "ignore"), hashlib.sha256).digest())
    if not hmac.compare_digest(expected.encode(), mac.encode("ascii", "ignore")):
        return None
    try:
        body = json.loads(_unb64(payload))
        if not isinstance(body, dict) or body.get("aud") != _managed_session_audience():
            return None
        owner_id = int(body["sub"])
        expires_at = int(body["exp"])
    except (ValueError, KeyError, TypeError):
        return None
    if body.get("scp") != MACHINE_SUMMARY_SCOPE or expires_at <= time.time():
        return None
    return MachineSummaryToken(owner_id=owner_id, scope=MACHINE_SUMMARY_SCOPE, expires_at=expires_at)


def machine_summary_token_allowed(method: str, normalized_path: str) -> bool:
    return (method.upper(), normalized_path) == MACHINE_SUMMARY_ALLOWED_ROUTE


__all__ = [
    "MACHINE_SUMMARY_ALLOWED_ROUTE",
    "MACHINE_SUMMARY_SCOPE",
    "MACHINE_SUMMARY_TOKEN_LIFETIME_SECONDS",
    "MACHINE_SUMMARY_TOKEN_PREFIX",
    "MachineSummaryToken",
    "issue_machine_summary_token",
    "machine_summary_token_allowed",
    "validate_machine_summary_token",
]
