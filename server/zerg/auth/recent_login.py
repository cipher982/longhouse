"""Step-up for actions that mint a standing credential.

A browser session can be stolen or ridden by script on the owner's own
origin. Minting a device token from one hands the thief a credential that
outlives the session, reaches every machine of the owner and, for steering,
runs commands there. So those actions need a login that just happened, not
just a valid session.

How it works: an access token minted *by a login* carries ``auth_time``
(tenant password/Google login in ``auth_browser``, the control plane's
handoff exchange for hosted tenants). A token minted by a *refresh* does not.
Access tokens live ten minutes, so "has ``auth_time`` and it is recent" means
the owner signed in within the last ``RECENT_LOGIN_MAX_AGE_SECONDS``. Anyone
else gets ``403 reauth_required`` and the web app sends them through sign-in
again (hosted: a fresh control-plane handoff, which re-prompts only if the
control-plane session is gone).

The strategies record ``request.state.auth_time`` for every request they
authenticate. A request with no such attribute never went through a session
strategy (``AUTH_DISABLED`` local dev, test dependency overrides) and is not
asked; production routes always go through one.
"""

from __future__ import annotations

import time
from typing import Final

from fastapi import HTTPException
from fastapi import Request
from fastapi import status

from zerg.config import get_settings

RECENT_LOGIN_MAX_AGE_SECONDS: Final = 600
REAUTH_REQUIRED_CODE: Final = "reauth_required"
_UNSET: Final = object()


def require_recent_login(request: Request, *, action: str, now: float | None = None) -> None:
    if get_settings().auth_disabled:
        return
    auth_time = getattr(request.state, "auth_time", _UNSET)
    if auth_time is _UNSET:
        return
    current = time.time() if now is None else now
    if isinstance(auth_time, int) and not isinstance(auth_time, bool) and 0 <= current - auth_time <= RECENT_LOGIN_MAX_AGE_SECONDS:
        return
    raise HTTPException(
        status_code=status.HTTP_403_FORBIDDEN,
        detail={
            "code": REAUTH_REQUIRED_CODE,
            "message": f"Sign in again to {action}. This keeps a stolen browser session from creating a permanent credential.",
        },
    )


__all__ = ["RECENT_LOGIN_MAX_AGE_SECONDS", "REAUTH_REQUIRED_CODE", "require_recent_login"]
