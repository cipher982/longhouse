"""What a device token may do beyond its own machine.

A device token (``zdt_``) is one machine's credential. It is stored as a plain
file that every agent session on that machine can read, so it authenticates
that machine's work and is not a stand-in for the owner signing in:

* it cannot list device tokens or revoke any token but itself;
* it can answer a provider prompt only on a session that runs on its own machine.

It cannot create a device token either: minting needs the owner signed in
recently (``auth/recent_login``). Automation that needs a token of its own
signs in as the owner (hosted QA does) rather than holding another token.

A request reaches these checks with one of two device principals: the
``DeviceToken`` row on the machine surface (``X-Agents-Token``), or the
``DeviceTokenUser`` identity a ``zdt_`` bearer resolves to on user routes.
Managed-session tokens are not device credentials; their own route allowlist
bounds them.
"""

from __future__ import annotations

from dataclasses import dataclass

from fastapi import HTTPException
from fastapi import status

from zerg.auth.caller import caller_principal
from zerg.auth.principal import DeviceTokenUser


@dataclass(frozen=True, slots=True)
class DeviceCredential:
    """The machine and token behind a request authenticated by a device token."""

    device_id: str
    token_id: str


def device_credential(principal: object) -> DeviceCredential | None:
    """Return the presenting device when ``principal`` came from a device token, else None."""

    from zerg.models.device_token import DeviceToken

    principal = caller_principal(principal)
    if isinstance(principal, DeviceTokenUser):
        return DeviceCredential(device_id=principal.device_id, token_id=principal.device_token_id)
    if isinstance(principal, DeviceToken):
        return DeviceCredential(device_id=str(principal.device_id or "").strip(), token_id=str(principal.id or "").strip())
    return None


def refuse_device_credential(principal: object, *, action: str) -> None:
    """Reject a device token for work that needs the owner signed in."""

    if device_credential(principal) is None:
        return
    raise HTTPException(
        status_code=status.HTTP_403_FORBIDDEN,
        detail={
            "code": "device_token_not_allowed",
            "message": f"A device token cannot {action}. Sign in to Longhouse to do this.",
        },
    )


def require_session_on_own_device(principal: object, session: object, *, action: str) -> None:
    """Reject a device token acting on a session that runs on another machine."""

    credential = device_credential(principal)
    if credential is None:
        return
    session_device_id = str(getattr(session, "device_id", "") or "").strip()
    if credential.device_id and credential.device_id == session_device_id:
        return
    raise HTTPException(
        status_code=status.HTTP_403_FORBIDDEN,
        detail={
            "code": "session_on_another_device",
            "message": f"A device token can only {action} for sessions on its own machine.",
        },
    )


__all__ = [
    "DeviceCredential",
    "device_credential",
    "refuse_device_credential",
    "require_session_on_own_device",
]
